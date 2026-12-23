// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2005-2014, 2018-2026 Intel Corporation
// Copyright (C) 2016-2017 Intel Deutschland GmbH
//! What the factory wrote on the card, `iwl_parse_nvm_data` of a radio before
//! the 8000 family, the channels its regulatory profile leaves, and the
//! calibration one image measures for the other, `iwl-phy-db.c`.
use super::wire::{half, word};
use crate::{
    Mac,
    wifi::{
        Band, Channel,
        regulatory::channel::{
            INDOOR_ONLY, NO_80MHZ, NO_160MHZ, NO_HT40MINUS, NO_HT40PLUS, NO_IR, RADAR,
        },
    },
};
use alloc::{collections::BTreeMap, format, string::String, vec::Vec};

/// `iwl_nvm_channels`: the order the card lists its channels in.
pub const CHANNELS: [u16; 39] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 36, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108,
    112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165,
];
/// `NUM_2GHZ_CHANNELS`.
const CHANNELS_2GHZ: usize = 14;

/// `NVM_SECTION_TYPE_*` of what a 7000-family radio must hold.
pub(super) const HARDWARE: u16 = 0;
pub(super) const SOFTWARE: u16 = 1;
pub(super) const CALIBRATION: u16 = 4;

/// `NVM_CHANNEL_*`.
const VALID: u32 = 1;
const ACTIVE: u32 = 1 << 3;
const RADAR_CHANNEL: u32 = 1 << 4;
const INDOOR: u32 = 1 << 5;
const WIDE_40: u32 = 1 << 9;
const WIDE_80: u32 = 1 << 10;

/// One radio's factory settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Factory {
    pub version: u16,
    pub address: Mac,
    pub band_2ghz: bool,
    pub band_5ghz: bool,
    pub ht: bool,
    pub vht: bool,
    /// `NVM_CHANNEL_*` flags in the order of [`CHANNELS`].
    pub channels: Vec<u32>,
}

impl Factory {
    /// From the hardware and software sections.
    pub(super) fn parse(hardware: &[u8], software: &[u8]) -> Result<Self, String> {
        let short = || {
            format!(
                "the card's factory memory is short ({} and {} bytes)",
                hardware.len(),
                software.len()
            )
        };
        // HW_ADDR, whose halfwords come byte-swapped.
        let raw: [u8; 6] = *hardware
            .get(2 * 0x15..)
            .and_then(<[u8]>::first_chunk)
            .ok_or_else(short)?;
        let address = Mac([raw[1], raw[0], raw[3], raw[2], raw[5], raw[4]]);
        if address.0[0] & 1 != 0 || address.0 == [0; 6] {
            return Err(String::from("the card holds no usable address"));
        }
        let field = |at: usize| half(software, 2 * at).ok_or_else(short);
        let sku = field(2)?;
        let channels = (0..CHANNELS.len())
            .map(|at| field(0x20 + at).map(u32::from))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            version: field(0)?,
            address,
            band_2ghz: sku & 1 != 0,
            band_5ghz: sku & 2 != 0,
            ht: sku & 4 != 0,
            vht: sku & 8 != 0,
            channels,
        })
    }

    /// `iwl_nvm_get_regdom_bw_flags` joined to `flags`, the country's.
    pub(super) fn restrict(&self, channel: Channel, flags: u32) -> Option<u32> {
        let at = CHANNELS.iter().position(|&known| known == channel.number)?;
        let own = *self.channels.get(at)?;
        let held = match channel.band {
            Band::Ghz2 => self.band_2ghz,
            Band::Ghz5 => self.band_5ghz,
            Band::Ghz6 => false,
        };
        if !held || own & VALID == 0 {
            return None;
        }
        let mut flags = flags | NO_160MHZ;
        let mut add = |when: bool, flag: u32| {
            if when {
                flags |= flag;
            }
        };
        let (above, below) = if at < CHANNELS_2GHZ {
            (channel.number <= 9, channel.number >= 5)
        } else {
            let first = (at - CHANNELS_2GHZ).is_multiple_of(2);
            (first, !first)
        };
        let wide = own & WIDE_40 != 0;
        add(!wide || !above, NO_HT40PLUS);
        add(!wide || !below, NO_HT40MINUS);
        add(own & WIDE_80 == 0, NO_80MHZ);
        add(own & ACTIVE == 0, NO_IR);
        add(own & RADAR_CHANNEL != 0, RADAR);
        add(own & INDOOR != 0, INDOOR_ONLY);
        Some(flags)
    }

    /// `iwl_mcc_update_resp_v3`, the profile the firmware runs under. The
    /// country it names, once its channels replaced the factory's.
    pub(super) fn regulate(&mut self, response: &[u8]) -> Result<[u8; 2], String> {
        let refused = || format!("a regulatory answer of {} bytes", response.len());
        let country = half(response, 4).ok_or_else(refused)?;
        let count = word(response, 12).ok_or_else(refused)? as usize;
        if count < CHANNELS.len() || response.len() != 16 + 4 * count {
            return Err(refused());
        }
        self.channels = (0..CHANNELS.len())
            .filter_map(|at| word(response, 16 + 4 * at))
            .collect();
        Ok(match country {
            0 => *b"00",
            country => country.to_be_bytes(),
        })
    }
}

/// `iwl_nvm_access_resp` of a read at `offset`: its bytes. `None` past the
/// section's end.
pub(super) fn chunk(response: &[u8], section: u16, offset: u16) -> Result<Option<&[u8]>, String> {
    let wrong = |what: &str| Err(format!("factory section {section} at {offset:#x}: {what}"));
    let (Some(at), Some(length), Some(status)) =
        (half(response, 0), half(response, 2), half(response, 6))
    else {
        return wrong("a short answer");
    };
    // READ_NVM_CHUNK_NOT_VALID_ADDRESS ends a section of whole chunks.
    if status == 1 && offset != 0 {
        return Ok(None);
    }
    if status != 0 {
        return wrong(&format!("status {status}"));
    }
    if at != offset {
        return wrong("an answer to another");
    }
    match response.get(8..8 + usize::from(length)) {
        Some(bytes) => Ok(Some(bytes)),
        None => wrong("a truncated answer"),
    }
}

/// `iwl_phy_db`: calibration results by kind and channel group.
#[derive(Default)]
pub(super) struct PhyDb(BTreeMap<(u16, u16), Vec<u8>>);

impl PhyDb {
    /// `IWL_PHY_DB_CFG` and `IWL_PHY_DB_CALIB_NCH`, then what comes by channel
    /// group: `IWL_PHY_DB_CALIB_CHG_PAPD` and `IWL_PHY_DB_CALIB_CHG_TXP`.
    const CONFIGURATION: u16 = 1;
    const ANY_CHANNEL: u16 = 2;
    const GROUPED: [u16; 2] = [4, 5];

    /// `iwl_phy_db_set_section`.
    pub(super) fn store(&mut self, notice: &[u8]) -> Result<(), String> {
        let wrong = || format!("a calibration result of {} bytes", notice.len());
        let kind = half(notice, 0).ok_or_else(wrong)?;
        let length = usize::from(half(notice, 2).ok_or_else(wrong)?);
        let data = notice.get(4..4 + length).ok_or_else(wrong)?;
        let group = if Self::GROUPED.contains(&kind) {
            half(data, 0).ok_or_else(wrong)?
        } else {
            0
        };
        self.0.insert((kind, group), data.to_vec());
        Ok(())
    }

    /// `iwl_send_phy_db_data`'s commands, whose order the keys have.
    pub(super) fn commands(&self) -> Result<Vec<Vec<u8>>, String> {
        for kind in [Self::CONFIGURATION, Self::ANY_CHANNEL] {
            if !self.0.contains_key(&(kind, 0)) {
                return Err(format!("the calibration left out its part {kind}"));
            }
        }
        Ok(self
            .0
            .iter()
            .filter(|((kind, _), data)| !data.is_empty() && matches!(*kind, 1 | 2 | 4 | 5))
            .map(|((kind, _), data)| {
                let mut command = kind.to_le_bytes().to_vec();
                command.extend_from_slice(&(data.len() as u16).to_le_bytes());
                command.extend_from_slice(data);
                command
            })
            .collect())
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}
