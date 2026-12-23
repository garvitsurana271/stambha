// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2012-2014, 2018-2026 Intel Corporation
// Copyright (C) 2013-2015 Intel Mobile Communications GmbH
// Copyright (C) 2016-2017 Intel Deutschland GmbH
//! The commands this firmware takes, byte for byte as `fw/api` lays them out
//! in the versions `iwlwifi-7265D-29.ucode` declares.
use crate::{
    Mac,
    wifi::{
        Band, Channel,
        station::{
            operations::ChannelDefinition,
            phy::{AccessCategory, Width},
        },
    },
};
use alloc::vec::Vec;
use zeroize::Zeroizing;

/// `enum iwl_legacy_cmds`, with its two wide companions.
pub(super) mod id {
    pub const ALIVE: u8 = 0x01;
    pub const ERROR: u8 = 0x02;
    pub const INIT_COMPLETE: u8 = 0x04;
    pub const PHY_CONTEXT: u8 = 0x08;
    pub const ADD_STA_KEY: u8 = 0x17;
    pub const ADD_STA: u8 = 0x18;
    pub const REMOVE_STA: u8 = 0x19;
    pub const TX: u8 = 0x1c;
    pub const SCD_QUEUE_CFG: u8 = 0x1d;
    pub const TXPATH_FLUSH: u8 = 0x1e;
    pub const MAC_CONTEXT: u8 = 0x28;
    pub const TIME_EVENT: u8 = 0x29;
    pub const TIME_EVENT_NOTICE: u8 = 0x2a;
    pub const BINDING: u8 = 0x2b;
    pub const TIME_QUOTA: u8 = 0x2c;
    pub const LINK_QUALITY: u8 = 0x4e;
    pub const SCAN: u8 = 0x51;
    pub const BT_REDUCED_POWER: u8 = 0x5c;
    pub const BT_COEX_CI: u8 = 0x5d;
    pub const PHY_CONFIGURATION: u8 = 0x6a;
    pub const PHY_DB_NOTICE: u8 = 0x6b;
    pub const PHY_DB: u8 = 0x6c;
    pub const SCAN_COMPLETE: u8 = 0x6d;
    pub const POWER_TABLE: u8 = 0x77;
    pub const NVM_ACCESS: u8 = 0x88;
    pub const TX_ANTENNAS: u8 = 0x98;
    pub const BT_CONFIG: u8 = 0x9b;
    pub const TX_POWER: u8 = 0x9f;
    pub const MAC_POWER: u8 = 0xa9;
    pub const RX_PHY: u8 = 0xc0;
    pub const RX_MPDU: u8 = 0xc1;
    pub const MCC_UPDATE: u8 = 0xc8;
    pub const BT_PROFILE: u8 = 0xce;
    pub const MULTICAST_FILTER: u8 = 0xd0;
    pub const SMART_FIFO: u8 = 0xd1;
    pub const BEACON_FILTER: u8 = 0xd2;
    /// `PHY_OPS_GROUP`'s temperature thresholds, `DATA_PATH_GROUP`'s DQA.
    pub const THERMAL: (u8, u8) = (4, 4);
    pub const DQA_ENABLE: (u8, u8) = (5, 0);
}

/// `enum iwl_ctxt_action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    Add = 1,
    Modify = 2,
    Remove = 3,
}

/// `FW_CTXT_INVALID`.
pub(super) const NONE: u32 = u32::MAX;
/// This radio's one interface, PHY context and binding, all of color zero.
const INTERFACE: u32 = 0;
/// `MAC_INDEX_AUX`.
const AUXILIARY: u32 = 4;
/// The AP's place among the firmware's stations, and the scan's.
pub(super) const AP: u8 = 0;
pub(super) const SCANNER: u8 = 1;
/// `ANT_A`, whose chain Bluetooth never takes, and both the card's antennas.
pub(super) const ANTENNA_A: u8 = 1;
pub(super) const ANTENNAS: u8 = 3;
/// `IWL_MAX_TID_COUNT`, which stands for management frames.
pub(super) const MANAGEMENT_TID: u8 = 8;
/// `n_scan_channels` of this firmware, and its probe's room.
const SCAN_CHANNELS: usize = 40;
const PROBE_BYTES: usize = 512;
/// `PROBE_OPTION_MAX`.
pub(super) const SCAN_SSIDS: usize = 20;

/// A command's bytes, in the order its fields come.
#[derive(Default)]
struct Fields(Vec<u8>);

impl Fields {
    fn b(mut self, values: &[u8]) -> Self {
        self.0.extend_from_slice(values);
        self
    }
    fn h(self, value: u16) -> Self {
        self.b(&value.to_le_bytes())
    }
    fn w(self, value: u32) -> Self {
        self.b(&value.to_le_bytes())
    }
    fn words(mut self, values: impl IntoIterator<Item = u32>) -> Self {
        for value in values {
            self.0.extend_from_slice(&value.to_le_bytes());
        }
        self
    }
    fn zeros(mut self, bytes: usize) -> Self {
        self.0.resize(self.0.len() + bytes, 0);
        self
    }
    fn done(self) -> Vec<u8> {
        self.0
    }
}

pub(super) fn half(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

pub(super) fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// `iwl_nvm_access_cmd`: read `length` bytes of `section` from `offset`.
pub(super) fn nvm_read(section: u16, offset: u16, length: u16) -> Vec<u8> {
    Fields::default()
        .b(&[0, 0])
        .h(section)
        .h(offset)
        .h(length)
        .done()
}

/// `iwl_phy_cfg_cmd_v1`.
pub(super) fn phy_configuration(sku: u32, calibration: [u32; 2]) -> Vec<u8> {
    Fields::default().w(sku).words(calibration).done()
}

/// `iwl_tx_ant_cfg_cmd`, and `iwl_dqa_enable_cmd`, each one word.
pub(super) fn single(value: u32) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

/// `iwl_bt_coex_cmd` as `iwl_mvm_send_bt_init_conf` fills it: the arbiter
/// decides, with SCO synchronised and 5 GHz spared.
pub(super) fn bluetooth() -> Vec<u8> {
    Fields::default().w(1).w((1 << 2) | 1 | (1 << 4)).done()
}

/// `iwl_bt_coex_reduced_txp_update_cmd`: whether frames to the AP go at less
/// power, which leaves Bluetooth the air beside them.
pub(super) fn quiet(quiet: bool) -> Vec<u8> {
    // BT_REDUCED_TX_POWER_BIT.
    single(u32::from(AP) | (u32::from(quiet) << 7))
}

/// `iwl_ci_mask` from channel 1: the Bluetooth channels under a Wi-Fi channel
/// of 20 MHz, of 40 MHz with its other half below, and above.
const BLUETOOTH_CHANNELS: [[u64; 3]; 14] = [
    [0x1fff, 0, 0x7fffff],
    [0xffff, 0, 0x3ffffff],
    [0x3fffc, 0, 0xffffffc],
    [0x1fffe0, 0, 0x7fffffe0],
    [0x7fff80, 0x7fffff, 0x1ffffff80],
    [0x3fffc00, 0x3ffffff, 0xffffffc00],
    [0xffff000, 0xffffffc, 0x3ffffff000],
    [0x7fff8000, 0x7fffffe0, 0xffffff8000],
    [0x1fffe0000, 0x1ffffff80, 0xfffffe0000],
    [0xffff00000, 0xffffffc00, 0],
    [0x3fffc00000, 0x3ffffff000, 0],
    [0xfffe000000, 0xffffff8000, 0],
    [0xfff8000000, 0xfffffe0000, 0],
    [0xfe00000000, 0, 0],
];

/// `iwl_bt_coex_ci_cmd`: the channel Bluetooth is to keep clear of, none away
/// from 2.4 GHz.
pub(super) fn bluetooth_channel(definition: Option<&ChannelDefinition>) -> Vec<u8> {
    let mask = definition
        .filter(|definition| definition.control.band == Band::Ghz2)
        .and_then(|definition| {
            let control = u32::from(definition.control.frequency_mhz);
            let width = match definition.width {
                Width::Mhz20 => 0,
                _ if definition.center1_mhz > control => 2,
                _ => 1,
            };
            let row = usize::from(definition.control.number).checked_sub(1)?;
            Some(BLUETOOTH_CHANNELS.get(row)?[width])
        })
        .unwrap_or(0);
    // The PHY context's number is zero, as is what there is no second of.
    Fields::default()
        .w(mask as u32)
        .w((mask >> 32) as u32)
        .words([0; 4])
        .done()
}

/// `iwl_sf_cfg_cmd`: the firmware's receive FIFO, `associated` or not.
/// `high_throughput` says what the AP is.
pub(super) fn smart_fifo(associated: Option<bool>) -> Vec<u8> {
    // SF_INIT_OFF and SF_FULL_ON; SF_W_MARK_SCAN, then the link's own.
    let (state, watermark) = match associated {
        None => (3, 8192),
        Some(true) => (1, 6144),
        Some(false) => (1, 4096),
    };
    let fields = Fields::default()
        .words([state, 4096, watermark])
        .words([1_000_000; 10]);
    match associated {
        None => fields.words([400, 160].repeat(5)),
        // Single unicast, aggregated unicast, multicast, BA, transmit reply.
        Some(_) => fields.words([2016, 320, 2016, 320, 10016, 2016, 2016, 320, 2016, 320]),
    }
    .done()
}

/// `iwl_device_power_cmd`: always awake.
pub(super) fn device_power() -> Vec<u8> {
    Fields::default().h(0).h(0).done()
}

/// `iwl_mac_power_cmd_v2` of a station that never sleeps, which keeps itself
/// alive every `POWER_KEEP_ALIVE_PERIOD_SEC` at least.
pub(super) fn mac_power(keep_alive: u16) -> Vec<u8> {
    Fields::default()
        .w(INTERFACE)
        .h(0)
        .h(keep_alive.max(25))
        .zeros(32)
        .done()
}

/// `iwl_beacon_filter_cmd` with its filter off, as far as an image without
/// `IWL_UCODE_TLV_API_BEACON_FILTER_V4` reads it. Such an image takes what
/// follows for the next command, and asserts on it.
pub(super) fn every_beacon() -> Vec<u8> {
    Fields::default().zeros(44).done()
}

/// `temp_report_ths_cmd` of no threshold: the firmware minds its heat.
pub(super) fn thermal() -> Vec<u8> {
    Fields::default().zeros(4 + 2 * 8).done()
}

/// `iwl_dev_tx_power_cmd` version 4: hold the interface to `dbm`, in eighths.
pub(super) fn transmit_power(eighths: u16) -> Vec<u8> {
    Fields::default()
        .w(0)
        .w(INTERFACE)
        .h(eighths)
        .zeros(6 + 20 + 4)
        .done()
}

fn width_code(width: Width) -> u8 {
    match width {
        Width::Mhz80 => 2,
        Width::Mhz40 => 1,
        _ => 0,
    }
}

/// `iwl_mvm_get_ctrl_pos`: where the control channel sits in the wide one.
fn control_position(definition: &ChannelDefinition) -> u8 {
    let control = i32::from(definition.control.frequency_mhz);
    let offset = control - definition.center1_mhz as i32;
    if definition.width == Width::Mhz20 || offset == 0 {
        return 0;
    }
    let steps = (offset.unsigned_abs().saturating_sub(10) / 20) as u8 & 3;
    // IWL_PHY_CTRL_POS_ABOVE.
    if offset > 0 { steps | 4 } else { steps }
}

/// `iwl_phy_context_cmd` version 1.
pub(super) fn phy_context(change: Change, context: u32, definition: &ChannelDefinition) -> Vec<u8> {
    let band = u8::from(definition.control.band == Band::Ghz2);
    // `iwl_mvm_rx_diversity_allowed`: a radio always awake
    // (IWL_POWER_SCHEME_CAM) hears its one stream through both antennas.
    let chains = 2;
    Fields::default()
        .w(context)
        .w(change as u32)
        .w(0)
        .w(0)
        .b(&[
            band,
            definition.control.number as u8,
            width_code(definition.width),
            control_position(definition),
        ])
        .w(u32::from(ANTENNAS))
        .w((u32::from(ANTENNAS) << 1) | (chains << 10) | (chains << 12))
        .w(0)
        .w(0)
        .done()
}

/// `iwl_binding_cmd_v1` of the interface to its PHY context.
pub(super) fn binding(change: Change) -> Vec<u8> {
    Fields::default()
        .w(0)
        .w(change as u32)
        .words([INTERFACE, NONE, NONE])
        .w(0)
        .done()
}

/// `iwl_time_quota_cmd_v1`: all of the air's time to the binding, or none.
pub(super) fn quota(associated: bool) -> Vec<u8> {
    let first = if associated {
        [0, 128, 0]
    } else {
        [NONE, 0, 0]
    };
    Fields::default()
        .words(first)
        .words([NONE, 0, 0].repeat(3))
        .done()
}

/// What the interface tells the firmware of its BSS.
#[derive(Clone, Debug)]
pub(super) struct Interface {
    pub address: Mac,
    pub bssid: Option<Mac>,
    /// `BSS_BASIC_RATES`, bit per rate, 1 Mb/s and 6 Mb/s first.
    pub cck: u8,
    pub ofdm: u8,
    pub short_slot: bool,
    pub short_preamble: bool,
    /// `MAC_PROT_FLG_*`.
    pub protection: u32,
    pub edca: Option<[AccessCategory; 4]>,
    pub high_throughput: bool,
    pub link: Option<Association>,
}

/// An association, timed by a beacon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Association {
    pub aid: u16,
    pub interval: u16,
    pub dtim_period: u8,
    pub beacon: BeaconTime,
}

/// When a beacon came, by its AP's clock and the card's, and how many beacons
/// before the next DTIM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BeaconTime {
    pub tsf: u64,
    pub device: u32,
    pub dtim_count: u8,
}

/// `ieee80211_set_wmm_default` for a station without WMM, by ACI.
const DEFAULT_EDCA: [(u8, u8, u8, u16); 4] =
    [(4, 10, 3, 0), (4, 10, 7, 0), (3, 4, 2, 94), (2, 3, 2, 47)];
/// Each ACI's transmit FIFO, which is also its place in the command.
pub(super) const FIFO_OF_ACI: [u8; 4] = [1, 0, 2, 3];

impl Interface {
    pub(super) fn new(address: Mac) -> Self {
        Self {
            address,
            bssid: None,
            cck: 0xf,
            // 6, 12 and 24 Mb/s, the mandatory ones.
            ofdm: 0x15,
            short_slot: true,
            short_preamble: false,
            protection: 0,
            edca: None,
            high_throughput: false,
            link: None,
        }
    }

    /// `iwl_mac_ctx_cmd` as `iwl_mvm_mac_ctxt_cmd_sta` fills it.
    pub(super) fn encode(&self, change: Change) -> Vec<u8> {
        let bssid = self.bssid.unwrap_or(Mac::BROADCAST);
        // MAC_FILTER_ACCEPT_GRP, and every beacon until associated.
        let filter = (1 << 2) | if self.link.is_none() { 1 << 6 } else { 0 };
        let mut categories = [[0u16; 4]; 5];
        for aci in 0..4u8 {
            let default = DEFAULT_EDCA[usize::from(aci)];
            let (minimum, maximum, aifsn, txop) = self
                .edca
                .as_ref()
                .and_then(|edca| edca.iter().find(|category| category.aci & 3 == aci))
                .map_or(default, |c| (c.ecw_min, c.ecw_max, c.aifsn, c.txop_32us));
            let window = |exponent: u8| ((1u32 << exponent.min(15)) - 1) as u16;
            let fifo = FIFO_OF_ACI[usize::from(aci)];
            categories[usize::from(fifo)] = [
                window(minimum),
                window(maximum),
                u16::from_le_bytes([aifsn, 1 << fifo]),
                txop.saturating_mul(32),
            ];
        }
        let qos = u32::from(self.edca.is_some()) | (u32::from(self.high_throughput) << 1);
        let mut fields = Fields::default()
            .w(INTERFACE)
            .w(change as u32)
            // FW_MAC_TYPE_BSS_STA, TSF_ID_A.
            .w(5)
            .w(0)
            .b(&self.address.0)
            .h(0)
            .b(&bssid.0)
            .h(0)
            .w(self.cck.into())
            .w(self.ofdm.into())
            .w(self.protection)
            .w(u32::from(self.short_preamble) << 5)
            .w(u32::from(self.short_slot) << 4)
            .w(filter)
            .w(qos);
        for category in categories {
            for value in category {
                fields = fields.h(value);
            }
        }
        // `iwl_mac_data_p2p_sta`, the union's largest.
        match &self.link {
            None => fields.zeros(48).done(),
            Some(link) => {
                let interval = u32::from(link.interval);
                let ahead = u32::from(link.beacon.dtim_count) * interval * 1024;
                fields
                    .w(1)
                    .w(link.beacon.device.wrapping_add(ahead))
                    .b(&link.beacon.tsf.wrapping_add(ahead.into()).to_le_bytes())
                    .w(interval)
                    .w(0)
                    .w(interval * u32::from(link.dtim_period.max(1)))
                    .w(0)
                    // `max_listen_interval`, mac80211's default.
                    .w(5)
                    .w(link.aid.into())
                    .w(link.beacon.device)
                    .zeros(4)
                    .done()
            }
        }
    }
}

/// `ADD_STA`'s `modify_mask`.
const MODIFY_ADD_BA: u8 = 1 << 3;
const MODIFY_REMOVE_BA: u8 = 1 << 4;
const MODIFY_QUEUES: u8 = 1 << 7;

/// What the peer's capabilities make of its station entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Peer {
    pub address: [u8; 6],
    pub aid: u16,
    /// `enum rtw_bandwidth`'s zero, one or two, of an HT or VHT peer.
    pub width: Option<u8>,
    /// The largest A-MPDU's exponent and the densest its MPDUs come.
    pub aggregate: u8,
    pub density: u8,
}

impl Peer {
    fn flags(&self) -> (u32, u32) {
        // FAT_EN, MIMO_EN and RTS_MIMO_PROT are always told.
        let mut mask = (3 << 26) | (3 << 28) | (1 << 17);
        let mut flags = 0;
        if let Some(width) = self.width {
            mask |= (0xf << 19) | (7 << 23);
            flags |= u32::from(width) << 26;
            flags |= u32::from(self.aggregate & 0xf) << 19;
            flags |= u32::from(self.density & 7) << 23;
        }
        (flags, mask)
    }

    fn encode(&self, change: StationChange, queues: u32) -> Vec<u8> {
        let (flags, mask) = self.flags();
        let (modify, add, remove, start) = match change {
            StationChange::Add | StationChange::Update | StationChange::Drain(_) => (0, 0, 0, 0),
            StationChange::Queues => (MODIFY_QUEUES, 0, 0, 0),
            StationChange::Agree { tid, start } => (MODIFY_ADD_BA, tid, 0, start),
            StationChange::Dismiss { tid } => (MODIFY_REMOVE_BA, 0, tid, 0),
        };
        let flags = match change {
            StationChange::Agree { .. } | StationChange::Dismiss { .. } => (0, 0),
            // STA_FLG_DRAIN_FLOW.
            StationChange::Drain(on) => (u32::from(on) << 12, 1 << 12),
            _ => (flags, mask),
        };
        station(StationFields {
            modify: change != StationChange::Add,
            interface: INTERFACE,
            address: self.address,
            station: AP,
            mask: modify,
            flags,
            add,
            remove,
            start,
            aid: self.aid,
            queues,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StationChange {
    Add,
    /// Its capabilities.
    Update,
    Queues,
    /// Whether what still waits for it is dropped.
    Drain(bool),
    /// A receive Block Ack agreement begins or ends.
    Agree {
        tid: u8,
        start: u16,
    },
    Dismiss {
        tid: u8,
    },
}

struct StationFields {
    modify: bool,
    interface: u32,
    address: [u8; 6],
    station: u8,
    mask: u8,
    flags: (u32, u32),
    add: u8,
    remove: u8,
    start: u16,
    aid: u16,
    queues: u32,
}

/// `iwl_mvm_add_sta_cmd_v7`, in which no TID ever aggregates.
fn station(s: StationFields) -> Vec<u8> {
    Fields::default()
        .b(&[u8::from(s.modify), 0])
        .h(0xffff)
        .w(s.interface)
        .b(&s.address)
        .h(0)
        .b(&[s.station, s.mask])
        .h(0)
        .w(s.flags.0)
        .w(s.flags.1)
        .b(&[s.add, s.remove])
        .h(s.start)
        .h(0)
        .h(0)
        .h(s.aid)
        .h(0)
        .w(s.queues)
        .done()
}

pub(super) fn peer(peer: &Peer, change: StationChange, queues: u32) -> Vec<u8> {
    peer.encode(change, queues)
}

/// `iwl_mvm_add_aux_sta`: the station a scan sends as, on `queue`.
pub(super) fn scanner(queue: u32) -> Vec<u8> {
    station(StationFields {
        modify: false,
        interface: AUXILIARY,
        address: [0; 6],
        station: SCANNER,
        mask: 0,
        flags: (0, 0),
        add: 0,
        remove: 0,
        start: 0,
        aid: 0,
        queues: 1 << queue,
    })
}

/// `iwl_mvm_rm_sta_cmd`.
pub(super) fn remove_station(station: u8) -> Vec<u8> {
    alloc::vec![station, 0, 0, 0]
}

/// `iwl_scd_txq_cfg_cmd`, on or off.
pub(super) fn queue(
    on: bool,
    queue: u8,
    station: u8,
    tid: u8,
    fifo: u8,
    aggregates: bool,
    start: u16,
) -> Vec<u8> {
    Fields::default()
        .b(&[
            0,
            station,
            tid,
            queue,
            u8::from(on),
            u8::from(aggregates),
            fifo,
            64,
        ])
        .h(start)
        .h(0)
        .done()
}

/// `iwl_tx_path_flush_cmd_v1` with `DUMP_TX_FIFO_FLUSH`.
pub(super) fn flush(queues: u32) -> Vec<u8> {
    Fields::default().w(queues).h(1 << 1).h(0).done()
}

/// `iwl_time_event_cmd`: keep to the channel for the exchange that joins,
/// `TE_BSS_STA_AGGRESSIVE_ASSOC`, at once and whole.
pub(super) fn begin_visit(duration: u32) -> Vec<u8> {
    Fields::default()
        .w(INTERFACE)
        .w(Change::Add as u32)
        .words([0, 0, 500, 0, 1, duration])
        .b(&[1, 0])
        .h(1 | (1 << 1) | (1 << 11))
        .done()
}

/// End the visit `unique` before its time.
pub(super) fn end_visit(unique: u32) -> Vec<u8> {
    Fields::default()
        .w(INTERFACE)
        .w(Change::Remove as u32)
        .w(unique)
        .zeros(24)
        .done()
}

/// `iwl_mcast_filter_cmd` that passes every group.
pub(super) fn every_group(bssid: Mac) -> Vec<u8> {
    Fields::default().b(&[0, 0, 0, 1]).b(&bssid.0).h(0).done()
}

/// A CCMP-128 key, `iwl_mvm_add_sta_key_cmd_v1`; `material` absent, it goes.
pub(super) fn key(
    entry: u8,
    index: u8,
    group: bool,
    protects_management: bool,
    material: Option<&[u8; 16]>,
) -> Zeroizing<Vec<u8>> {
    // STA_KEY_FLG_WEP_KEY_MAP with STA_KEY_FLG_CCM, or STA_KEY_NOT_VALID.
    let kind: u16 = (1 << 3) | if material.is_some() { 2 } else { 1 << 11 };
    let flags = kind
        | (u16::from(index & 3) << 8)
        | (u16::from(group) << 14)
        | (u16::from(protects_management) << 15);
    let mut fields = Fields(Vec::with_capacity(64)).b(&[AP, entry]).h(flags);
    fields = match material {
        Some(material) => fields.b(material),
        None => fields.zeros(16),
    };
    // The rest of a 32-byte key; the receive counter, whose replays the host
    // checks; TKIP's.
    Zeroizing::new(fields.zeros(16 + 16 + 2 + 10).done())
}

/// `iwl_lq_cmd`: the rates a frame to the AP tries, best first.
pub(super) fn link_quality(rates: &[u32; 16], delimiter: u8, color: u8) -> Vec<u8> {
    Fields::default()
        .b(&[AP, 0])
        .h(0)
        .b(&[(color & 7) << 1, delimiter, ANTENNA_A, ANTENNAS])
        .b(&[0; 4])
        .h(4000)
        .b(&[3, 63])
        .w(0)
        .words(*rates)
        .w(0)
        .done()
}

/// One scan's channels, names and probe.
pub(super) struct Scan<'a> {
    pub channels: &'a [Channel],
    /// The networks asked for by name; an empty name asks everyone. None at
    /// all only listens.
    pub names: &'a [Vec<u8>],
    pub address: Mac,
    /// Whether a link waits meanwhile, which the scan then returns to.
    pub associated: bool,
    /// The probe's elements on 2.4 GHz, on 5 GHz and on both.
    pub elements: [&'a [u8]; 3],
}

impl Scan<'_> {
    /// `iwl_scan_req_lmac` as `iwl_mvm_scan_lmac` fills it. `None` when it
    /// does not fit what this firmware takes.
    pub(super) fn encode(&self) -> Option<Vec<u8>> {
        if self.channels.is_empty()
            || self.channels.len() > SCAN_CHANNELS
            || self.names.len() > SCAN_SSIDS
            || self.names.iter().any(|name| name.len() > 32)
        {
            return None;
        }
        // `iwl_mvm_scan_rx_chain`: listen on both.
        let antennas = u16::from(ANTENNAS);
        // PASS_ALL and EXTENDED_DWELL.
        let mut flags = 1 | (1 << 7);
        if self.names.is_empty() {
            flags |= 1 << 1;
        } else if let [only] = self.names
            && !only.is_empty()
        {
            flags |= 1 << 2;
        }
        // SEQ_CTL and BT_DIS; 1 Mb/s and 6 Mb/s.
        let transmit = (1 << 13) | (1 << 12);
        let fields = Fields::default()
            .w(0)
            // IWL_SCAN_DWELL_ACTIVE is 10 ms, which a link that waits needs.
            // With none, the answers get mac80211's own 30 ms
            // (IEEE80211_CHANNEL_TIME).
            .b(&[
                self.channels.len() as u8,
                if self.associated { 10 } else { 30 },
                110,
                44,
                90,
                0,
            ])
            .h((antennas << 1) | (antennas << 7) | (antennas << 4) | 1)
            .w(flags)
            // `scan_timing` of IWL_SCAN_TYPE_WILD, or of none to return to.
            .words(if self.associated { [120, 30] } else { [0, 0] })
            .w(u32::from(self.channels[0].band == Band::Ghz2))
            .w((1 << 2) | (1 << 6))
            .w(transmit)
            .w(super::rates::legacy(Band::Ghz2, 0, ANTENNA_A))
            .b(&[SCANNER, 0, 0, 0])
            .w(transmit)
            .w(super::rates::legacy(Band::Ghz5, 0, ANTENNA_A))
            .b(&[SCANNER, 0, 0, 0]);
        // `iwl_scan_build_ssids`, the last name first. A broadcast name has an
        // empty entry of its own.
        let mut fields = fields;
        let mut bitmap = 0u32;
        for (entry, name) in self.names.iter().rev().enumerate() {
            bitmap |= 1 << (entry + 1);
            fields = fields
                .b(&[0, name.len() as u8])
                .b(name)
                .zeros(32 - name.len());
        }
        let entries = self.names.len();
        fields = fields
            .zeros((SCAN_SSIDS - entries) * 34)
            .w(6)
            .w(1)
            .w(0)
            .h(0)
            .b(&[1, 1])
            .zeros(4 + 8);
        for channel in self.channels {
            // IWL_UNIFIED_SCAN_CHANNEL_PARTIAL.
            fields = fields.w((1 << 28) | bitmap).h(channel.number).h(1).w(0);
        }
        fields = fields.zeros((SCAN_CHANNELS - self.channels.len()) * 12);
        let mut probe = alloc::vec![0u8; 24];
        probe[0] = 0x40;
        probe[4..10].fill(0xff);
        probe[10..16].copy_from_slice(&self.address.0);
        probe[16..22].fill(0xff);
        probe.extend([0, 0]);
        let mut segments = alloc::vec![(0u16, probe.len() as u16)];
        for elements in self.elements {
            segments.push((probe.len() as u16, elements.len() as u16));
            probe.extend_from_slice(elements);
        }
        if probe.len() > PROBE_BYTES {
            return None;
        }
        for (offset, length) in segments {
            fields = fields.h(offset).h(length);
        }
        let room = PROBE_BYTES - probe.len();
        Some(fields.b(&probe).zeros(room).done())
    }
}

/// One frame's `iwl_tx_cmd_v6_params`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Transmission<'a> {
    pub frame: &'a [u8],
    pub header: usize,
    /// The pairwise key, when the card is to encrypt.
    pub key: Option<&'a [u8; 16]>,
    /// A rate of its own; without one, the station's table.
    pub rate: Option<u32>,
    /// `iwl_mvm_bt_coex_tx_prio`.
    pub priority: u8,
    /// `PM_FRAME_*`.
    pub pm_timeout: u16,
    /// The card numbers the frame.
    pub numbered: bool,
    pub tid: u8,
}

/// The bytes of a transmit command before its 802.11 header, with the four of
/// its own header.
pub(super) const TX_HEADER: usize = 4 + 56;

impl Transmission<'_> {
    /// Whether two bytes pad the 802.11 header to a word.
    pub(super) fn padded(&self) -> bool {
        !self.header.is_multiple_of(4)
    }

    /// The command for descriptor `sequence`, its first bytes at `address`.
    pub(super) fn encode(&self, sequence: u16, address: u64) -> Zeroizing<Vec<u8>> {
        let group = self.frame[4] & 1 != 0;
        let flags = u32::from(!group) << 3
            | u32::from(self.rate.is_none()) << 4
            | u32::from(self.priority & 3) << 11
            | u32::from(self.numbered) << 13
            | u32::from(self.padded()) << 20;
        let iv = if self.key.is_some() { 8 } else { 0 };
        let words = ((self.header + iv) / 2) as u16;
        // TX_CMD_OFFLD_PAD beside the header's size.
        let assist = (words << 8) | (u16::from(self.padded()) << 13);
        let scratch = address + 4 + 8;
        let fields = Fields(Vec::with_capacity(TX_HEADER + 32))
            .b(&[id::TX, 0])
            .h(sequence)
            .h(self.frame.len() as u16)
            .h(assist)
            .w(flags)
            .w(0)
            .w(self.rate.unwrap_or(0))
            .b(&[AP, if self.key.is_some() { 2 } else { 0 }, 0, 0])
            .b(self.key.unwrap_or(&[0; 16]))
            .w(0)
            .w(u32::MAX)
            .w(scratch as u32)
            .b(&[(scratch >> 32) as u8, 60, 15, self.tid])
            .h(self.pm_timeout)
            .h(0)
            .b(&self.frame[..self.header])
            .zeros(if self.padded() { 2 } else { 0 });
        Zeroizing::new(fields.done())
    }

    /// `iwl_txq_gen1_update_byte_cnt_tbl`'s entry.
    pub(super) fn byte_count(&self) -> u16 {
        let mic = if self.key.is_some() { 8 } else { 0 };
        let words = (self.frame.len() + 4 + 4 + mic).div_ceil(4) as u16;
        (words & 0xfff) | (u16::from(AP) << 12)
    }
}

/// `iwl_tx_resp_v3` of one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Transmitted {
    pub acknowledged: bool,
    pub status: u8,
    /// Tries the AP did not answer, those Bluetooth held aside.
    pub retries: u8,
    /// The color of the rate table it went by.
    pub color: u8,
    pub rate: u32,
    /// The queue's first descriptor the card still owes.
    pub next: u8,
}

impl Transmitted {
    /// `TX_STATUS_FAIL_BT_RETRY`.
    pub(super) fn blocked(&self) -> bool {
        self.status == 0x8a
    }

    pub(super) fn parse(data: &[u8]) -> Option<Self> {
        let frames = usize::from(*data.first()?);
        let status = half(data, 36)?;
        let next = word(data, 36 + 4 * frames)?;
        Some(Self {
            // TX_STATUS_SUCCESS and TX_STATUS_DIRECT_DONE.
            acknowledged: matches!(status & 0xff, 1 | 2),
            status: status as u8,
            retries: data[3],
            // TX_RES_RATE_TABLE_COL_GET.
            color: (data[32] >> 4) & 7,
            rate: word(data, 4)?,
            next: next as u8,
        })
    }
}

/// `iwl_rx_phy_info`, which precedes the frames it describes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Arrival {
    pub device: u32,
    pub tsf: u64,
    pub band_2ghz: bool,
    pub channel: u16,
    pub signal_dbm: Option<i8>,
    /// `rate_n_flags`.
    pub rate: u32,
}

impl Arrival {
    pub(super) fn parse(data: &[u8]) -> Option<Self> {
        let tsf = u64::from_le_bytes(*data.get(8..)?.first_chunk()?);
        let energy = word(data, 24 + 4)?;
        let strongest = [energy as u8, (energy >> 8) as u8]
            .into_iter()
            .filter(|&energy| energy != 0)
            .min();
        Some(Self {
            device: word(data, 4)?,
            tsf,
            band_2ghz: half(data, 20)? & 1 != 0,
            channel: half(data, 22)?,
            signal_dbm: strongest.map(|energy| -(energy.min(127) as i8)),
            rate: word(data, 24 + 32).unwrap_or(0),
        })
    }
}

/// Why a frame is not taken: it came damaged, or its MIC does not match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unfit {
    Damaged,
    Altered,
}

/// A frame out of `REPLY_RX_MPDU_CMD`: its bytes, and whether the card
/// decrypted them.
pub(super) fn received(data: &[u8]) -> core::result::Result<(&[u8], bool), Unfit> {
    let count = usize::from(half(data, 0).ok_or(Unfit::Damaged)?);
    let frame = data.get(4..4 + count).ok_or(Unfit::Damaged)?;
    let status = word(data, 4 + count).ok_or(Unfit::Damaged)?;
    // CRC_OK and OVERRUN_OK.
    if status & 3 != 3 || frame.len() < 10 {
        return Err(Unfit::Damaged);
    }
    let protected = frame[1] & 0x40 != 0;
    match (status >> 8) & 7 {
        // Not encrypted for the card, or by a way it does not know.
        0 | 7 => Ok((frame, false)),
        // CCM, whose MIC it checks.
        2 if protected && status & (1 << 6) == 0 => Err(Unfit::Altered),
        2 => Ok((frame, protected)),
        _ => Ok((frame, false)),
    }
}

/// The DTIM count and period of a beacon's TIM, with its AP's TSF.
pub(super) fn beacon(frame: &[u8]) -> Option<(Mac, u64, u8, u8)> {
    if *frame.first()? != 0x80 {
        return None;
    }
    let bssid = Mac(*frame.get(16..)?.first_chunk()?);
    let tsf = u64::from_le_bytes(*frame.get(24..)?.first_chunk()?);
    let mut rest = frame.get(36..)?;
    while let [id, length, tail @ ..] = rest {
        let body = tail.get(..usize::from(*length))?;
        if let (5, [count, period, ..]) = (*id, body) {
            return Some((bssid, tsf, *count, *period));
        }
        rest = &tail[usize::from(*length)..];
    }
    None
}
