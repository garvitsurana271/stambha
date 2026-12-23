// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2012-2014, 2018-2026 Intel Corporation
// Copyright (C) 2013-2015 Intel Mobile Communications GmbH
// Copyright (C) 2016-2017 Intel Deutschland GmbH
//! The radio as `mvm` runs it: its two firmware images brought up in turn,
//! then the one interface, channel and AP a station asks for.
use super::{
    super::{
        boot::BootIo,
        firmware::{Firmware, ImageKind},
        mcc,
    },
    FIRMWARE,
    nvm::{self, Factory, PhyDb},
    rates::{self, Adaptation, Passage, Reach},
    transport::{
        Answer, Event, FIRST_DATA_QUEUE, MANAGEMENT_QUEUE, Notice, SCAN_QUEUE, Sent, Transport,
    },
    wire::{
        self, Arrival, Association, BeaconTime, Change, Interface, MANAGEMENT_TID, Peer,
        StationChange, Transmission, Unfit, id, word,
    },
};
use crate::{
    Clock, Mac,
    bus::dma::{mapping::DmaDomain, memory::PageSource},
    wifi::{
        Band, Channel,
        connection::keeper::Recovery,
        realtek::{
            commands::{RateInfo, Report},
            descriptor::Packet,
            station::{CamKey, Device, Incoming, Received, ScanPlan},
            transmit::Queue,
        },
        scan::Outcome,
        station::{
            AssociationContext,
            operations::ChannelDefinition,
            phy::{AccessCategory, Width},
        },
    },
};
use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::fmt;
use zeroize::Zeroizing;

type Result<T> = core::result::Result<T, String>;

/// `CPU1_CPU2_SEPARATOR_SECTION`: what follows is another processor's, which
/// this card has not.
const SEPARATOR: u32 = 0xffff_cccc;
/// `IWL_UCODE_TLV_DEF_CALIB`, by image.
const DEFAULT_CALIBRATION: u32 = 22;
/// `MVM_UCODE_CALIB_TIMEOUT`.
const CALIBRATION_US: u32 = 2_000_000;
/// `IWL_NVM_DEFAULT_CHUNK_SIZE`.
const FACTORY_CHUNK: u16 = 2048;
/// More than any section of such a card holds.
const FACTORY_BYTES: usize = 16 * 1024;
/// `IWL_MVM_TE_SESSION_PROTECTION_MAX_TIME_MS` and `..._MIN_TIME_MS`, in TU.
const VISIT_TU: u32 = 600;
/// `IEEE80211_AUTH_TIMEOUT_SAE`, which `iwl_mvm_protect_assoc` lets extend it,
/// and what must be left of it for the exchange's next frame.
const EXCHANGE_TU: u32 = 2000;
const EXCHANGE_LEFT_US: u64 = 1_000_000;
const VISIT_LEFT_US: u64 = 200_000;
/// How long a visit may take to begin: `max_delay`, and the answer's way.
const VISIT_WAIT_US: u64 = 600_000;
/// The longest a flushed queue takes to empty.
const DRAIN_US: u32 = 200_000;
/// And for the frame that says so to the AP.
const FAREWELL_US: u32 = 20_000;
/// How often the card is asked whether it failed, which an interrupt tells
/// Linux. What it received, memory says at every look.
const ASK_US: u64 = 20_000;
/// How long a link holds its first key before frames go at less power. Linux
/// takes the AP's signal from the firmware's statistics, which come once the
/// link is up: joining it and its handshake go at full power.
const STEADY_US: u64 = 5_000_000;
/// A beacon this old still times the DTIM: a clock drifts little in it.
const BEACON_US: u64 = 2_000_000;
/// `CAM_AES`.
const AES: u8 = 4;
/// `RTW_SEC_...` of a packet the device encrypts under CCMP.
const CCMP: u8 = 3;

/// The radio's stay on a channel it has no quota for yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visit {
    None,
    /// Asked for, to begin before the time given.
    Asked {
        unique: u32,
        by: u64,
        length: u32,
    },
    Here {
        unique: u32,
        until: u64,
    },
}

/// The association that a beacon has yet to time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Awaited {
    aid: u16,
    interval: u16,
    dtim_period: u8,
}

/// `iwl_bt_coex_prof_old_notif`, as far as one link of one stream heeds it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Bluetooth {
    /// `BT_OFF` to `BT_VERY_HIGH_TRAFFIC`.
    activity: u32,
    /// `iwl_bt_coex_lut_type` of the link's channel.
    table: u32,
    notices: u32,
    /// Whether frames to the AP go at less power, and those Bluetooth cut.
    quiet: bool,
    cut: u32,
}

struct HeldKey {
    entry: u8,
    index: u8,
    group: bool,
}

pub struct Radio<Q: BootIo> {
    transport: Transport<Q>,
    clock: Clock,
    /// When the card was last asked whether it failed.
    asked: u64,
    factory: Factory,
    interface: Interface,
    /// The channel the PHY context holds, and whether the interface is on it.
    channel: Option<ChannelDefinition>,
    bound: bool,
    peer: Option<Peer>,
    /// The peer's queues, bit per queue.
    queues: u32,
    /// The next sequence number of each TID.
    sequence: [u16; 8],
    keys: Vec<HeldKey>,
    pairwise: Option<Zeroizing<[u8; 16]>>,
    /// When the link had its first pairwise key.
    keyed: Option<u64>,
    adaptation: Option<Adaptation>,
    visit: Visit,
    aid: u16,
    awaited: Option<Awaited>,
    /// The last beacon of the interface's BSS, and when it came.
    beacon: Option<(BeaconTime, u64)>,
    arrival: Arrival,
    scanning: bool,
    /// The last `BT_COEX_CI`, and how the air is shared with Bluetooth.
    shared: Vec<u8>,
    bluetooth: Bluetooth,
    /// Whether the firmware failed on being told of less power.
    loud: bool,
    /// The mean signal of the BSS's beacons, in sixteenths of a dBm.
    strength: Option<i32>,
    /// Scans asked for and ended, frames heard and frames the AP
    /// acknowledged or not, for [`Device::diagnostic`].
    counts: [u32; 5],
    /// Frames that came damaged and those whose MIC did not match, and the
    /// signal and rate of the latest one deciphered, for the log.
    unfit: [u32; 2],
    latest: Option<(i8, u32)>,
    /// How the last frame that failed did, and the rate it began at.
    failed: Option<(u8, u32)>,
    lost: bool,
    /// A lost card that did not confirm its stop, which nothing restarts.
    stuck: bool,
    told: bool,
    /// The firmware file, which [`Device::recover`] starts from, and the
    /// calibration of the card restarted halfway.
    file: Option<&'static [u8]>,
    calibrated: Option<PhyDb>,
}

/// What the bring-up found, for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub revision: u32,
    pub firmware: String,
    pub factory: Factory,
    pub calibrations: usize,
    pub country: [u8; 2],
}

impl fmt::Display for Found {
    /// The address stays out: this line goes to the boot log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            revision,
            firmware,
            factory,
            calibrations,
            country,
        } = self;
        let barred: Vec<u16> = super::nvm::CHANNELS
            .iter()
            .zip(&factory.channels)
            .filter_map(|(&number, flags)| (flags & 1 == 0).then_some(number))
            .collect();
        write!(
            f,
            "Intel Wireless-AC 3165 (experimental) runs: revision {revision:#x}, firmware \
             {firmware}, NVM {:#x}, {calibrations} calibrations, card's country {}, all channels \
             but {barred:?}, 2.4 GHz {}, 5 GHz {}",
            factory.version,
            country.escape_ascii(),
            factory.band_2ghz,
            factory.band_5ghz,
        )
    }
}

/// A step of the bring-up, which names itself in what went wrong.
fn step<T>(name: &str, result: Result<T>) -> Result<T> {
    result.map_err(|error| format!("{name}: {error}"))
}

/// One image's calibration triggers, `mvm->fw->default_calib`.
fn calibration(firmware: &Firmware<'_>, image: u32) -> Result<[u32; 2]> {
    firmware
        .tlvs()
        .iter()
        .filter(|tlv| tlv.kind == DEFAULT_CALIBRATION)
        .find(|tlv| word(tlv.data, 0) == Some(image))
        .and_then(|tlv| Some([word(tlv.data, 4)?, word(tlv.data, 8)?]))
        .ok_or_else(|| format!("{FIRMWARE} has no calibration triggers for image {image}"))
}

/// Start `image`, and the Bluetooth arbiter either image wants first.
fn start_image<Q: BootIo>(
    transport: &mut Transport<Q>,
    firmware: &Firmware<'_>,
    image: ImageKind,
    phy_sku: u32,
) -> Result<()> {
    let sections = firmware
        .sections()
        .iter()
        .filter(|section| section.image == image && !section.secure)
        .take_while(|section| section.offset != SEPARATOR)
        .map(|section| (section.offset, section.data));
    transport.start(sections, phy_sku)
}

fn accept(command: u8, answer: Answer) -> Result<Vec<u8>> {
    answer.map_err(|error| format!("the firmware refused command {command:#x} ({error:#x})"))
}

fn command<Q: BootIo>(transport: &mut Transport<Q>, id: u8, data: &[u8]) -> Result<Vec<u8>> {
    let answer = transport.send(id, data)?;
    accept(id, answer)
}

/// `iwl_nvm_read_section`.
fn factory_section<Q: BootIo>(transport: &mut Transport<Q>, section: u16) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while bytes.len() < FACTORY_BYTES {
        let offset = bytes.len() as u16;
        let request = wire::nvm_read(section, offset, FACTORY_CHUNK);
        let answer = command(transport, id::NVM_ACCESS, &request)?;
        let Some(read) = nvm::chunk(&answer, section, offset)? else {
            break;
        };
        bytes.extend_from_slice(read);
        if read.len() < usize::from(FACTORY_CHUNK) {
            break;
        }
    }
    Ok(bytes)
}

impl<Q: BootIo> Radio<Q> {
    /// `iwl_run_init_mvm_ucode`, then `iwl_mvm_up`: a radio that scans and
    /// joins, and what it is.
    pub(super) fn bring_up(
        io: Q,
        pages: &dyn PageSource,
        domain: &Arc<dyn DmaDomain>,
        clock: Clock,
        firmware: &Firmware<'_>,
    ) -> Result<(Self, Found)> {
        let phy_sku = firmware
            .phy_sku()
            .ok_or_else(|| format!("{FIRMWARE} names no PHY"))?;
        let triggers = [calibration(firmware, 0)?, calibration(firmware, 1)?];
        let mut transport = Transport::new(io, pages, domain)?;
        let started = |transport: &mut Transport<Q>| {
            let (factory, calibrations) =
                Self::calibrate(transport, firmware, phy_sku, triggers[1])?;
            step("stop between images", transport.stop())?;
            let country = Self::run(transport, firmware, phy_sku, triggers[0], &calibrations)?;
            Ok((factory, calibrations, country))
        };
        let (mut factory, calibrations, regulatory) = match started(&mut transport) {
            Ok(started) => started,
            Err(error) => return Err(transport.explain(error)),
        };
        let country = step("regulatory profile", factory.regulate(&regulatory))?;
        let end = firmware
            .human_readable()
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(64);
        let found = Found {
            revision: transport.card.revision(),
            firmware: String::from_utf8_lossy(&firmware.human_readable()[..end]).into_owned(),
            factory: factory.clone(),
            calibrations: calibrations.len(),
            country,
        };
        let mut radio = Self {
            transport,
            clock,
            asked: 0,
            interface: Interface::new(factory.address),
            factory,
            channel: None,
            bound: false,
            peer: None,
            queues: 0,
            sequence: [0; 8],
            keys: Vec::new(),
            pairwise: None,
            keyed: None,
            adaptation: None,
            visit: Visit::None,
            aid: 0,
            awaited: None,
            beacon: None,
            arrival: Arrival::default(),
            scanning: false,
            shared: wire::bluetooth_channel(None),
            bluetooth: Bluetooth::default(),
            loud: false,
            strength: None,
            counts: [0; 5],
            unfit: [0; 2],
            latest: None,
            failed: None,
            lost: false,
            stuck: false,
            told: false,
            file: None,
            calibrated: None,
        };
        step("interface", radio.add_interface())?;
        Ok((radio, found))
    }

    /// `iwl_run_init_mvm_ucode`.
    fn calibrate(
        transport: &mut Transport<Q>,
        firmware: &Firmware<'_>,
        phy_sku: u32,
        triggers: [u32; 2],
    ) -> Result<(Factory, PhyDb)> {
        step(
            "calibration image",
            start_image(transport, firmware, ImageKind::Init, phy_sku),
        )?;
        step(
            "Bluetooth arbiter",
            command(transport, id::BT_CONFIG, &wire::bluetooth()),
        )?;
        let factory = step(
            "factory memory",
            (|| {
                let hardware = factory_section(transport, nvm::HARDWARE)?;
                let software = factory_section(transport, nvm::SOFTWARE)?;
                if factory_section(transport, nvm::CALIBRATION)?.is_empty() {
                    return Err(String::from("no calibration section"));
                }
                Factory::parse(&hardware, &software)
            })(),
        )?;
        if !transport.card.radio_allowed()? {
            return Err(String::from("a switch holds the radio off (RF-kill)"));
        }
        step(
            "calibration",
            (|| {
                let antennas = wire::single(wire::ANTENNAS.into());
                command(transport, id::TX_ANTENNAS, &antennas)?;
                let request = wire::phy_configuration(phy_sku, triggers);
                command(transport, id::PHY_CONFIGURATION, &request)?;
                let mut calibrations = PhyDb::default();
                loop {
                    let notice = transport.wait_for(CALIBRATION_US, "result", |notice| {
                        notice.group == 0
                            && matches!(notice.command, id::PHY_DB_NOTICE | id::INIT_COMPLETE)
                    })?;
                    if notice.command == id::INIT_COMPLETE {
                        return Ok((factory, calibrations));
                    }
                    calibrations.store(&notice.data)?;
                }
            })(),
        )
    }

    /// `iwl_mvm_up`, whose answer is the regulatory profile.
    fn run(
        transport: &mut Transport<Q>,
        firmware: &Firmware<'_>,
        phy_sku: u32,
        triggers: [u32; 2],
        calibrations: &PhyDb,
    ) -> Result<Vec<u8>> {
        step(
            "runtime image",
            start_image(transport, firmware, ImageKind::Runtime, phy_sku),
        )?;
        step(
            "runtime setup",
            (|| {
                // Linux also asks for the layout of the card's memory here,
                // for its crash dumps alone. This image has it at a command
                // of its own (IWL_UCODE_TLV_CAPA_EXTEND_SHARED_MEM_CFG) and
                // asserts BAD_COMMAND on the older 0x25.
                // Linux goes on without what this one and the thermal one
                // set up.
                let _ = transport.send(id::SMART_FIFO, &wire::smart_fifo(None))?;
                let antennas = wire::single(wire::ANTENNAS.into());
                command(transport, id::TX_ANTENNAS, &antennas)?;
                for part in calibrations.commands()? {
                    command(transport, id::PHY_DB, &part)?;
                }
                let request = wire::phy_configuration(phy_sku, triggers);
                command(transport, id::PHY_CONFIGURATION, &request)?;
                command(transport, id::BT_CONFIG, &wire::bluetooth())?;
                let answer = transport.send_wide(id::DQA_ENABLE, &wire::single(0))?;
                accept(id::DQA_ENABLE.1, answer)?;
                let start = transport.open(SCAN_QUEUE)?;
                // IWL_MVM_TX_FIFO_MCAST.
                let queue = wire::queue(
                    true,
                    SCAN_QUEUE,
                    wire::SCANNER,
                    MANAGEMENT_TID,
                    5,
                    false,
                    start,
                );
                command(transport, id::SCD_QUEUE_CFG, &queue)?;
                let answer = command(transport, id::ADD_STA, &wire::scanner(SCAN_QUEUE.into()))?;
                added(&answer)?;
                let _ = transport.send_wide(id::THERMAL, &wire::thermal())?;
                command(transport, id::POWER_TABLE, &wire::device_power())?;
                let request = mcc::Request::current(firmware)
                    .bytes()
                    .map_err(|error| format!("{error:?}"))?;
                command(transport, id::MCC_UPDATE, &request)
            })(),
        )
    }

    /// `iwl_mvm_mac_add_interface`.
    fn add_interface(&mut self) -> Result<()> {
        let context = self.interface.encode(Change::Add);
        self.command(id::MAC_CONTEXT, &context)?;
        self.command(id::MAC_POWER, &wire::mac_power(0))?;
        self.command(id::BEACON_FILTER, &wire::every_beacon())?;
        Ok(())
    }

    /// A step after which the card is beyond this driver's help when it
    /// failed: it is stopped, so that nothing of it runs on unwatched.
    fn vital<T>(&mut self, result: Result<T>) -> Result<T> {
        result.map_err(|error| {
            if self.lost {
                return error;
            }
            self.lost = true;
            let error = self.transport.explain(error);
            self.halt(error)
        })
    }

    /// Stop the lost card for `error`, which it returns.
    fn halt(&mut self, error: String) -> String {
        self.calibrated = None;
        match self.transport.stop() {
            Ok(()) => error,
            Err(stop) => {
                self.stuck = true;
                format!("{error}; {stop}")
            }
        }
    }

    /// Let [`Device::recover`] start the card again from `file`, the one it
    /// was brought up from.
    pub(super) fn keep(&mut self, file: &'static [u8]) {
        self.file = Some(file);
    }

    /// One half of `iwl_mvm_up` on the stopped card, as the bring-up has it:
    /// the calibration image, or the runtime image and the interface.
    fn restart(&mut self) -> Result<Recovery> {
        let file = self.file.ok_or("no firmware to start again")?;
        let firmware = Firmware::parse(file).map_err(|error| format!("{FIRMWARE}: {error:?}"))?;
        let phy_sku = firmware
            .phy_sku()
            .ok_or_else(|| format!("{FIRMWARE} names no PHY"))?;
        step("stop before an image", self.transport.stop())?;
        let Some(calibrations) = self.calibrated.take() else {
            let triggers = calibration(&firmware, 1)?;
            let (_, calibrations) =
                Self::calibrate(&mut self.transport, &firmware, phy_sku, triggers)?;
            self.calibrated = Some(calibrations);
            return Ok(Recovery::Pending);
        };
        let triggers = calibration(&firmware, 0)?;
        Self::run(
            &mut self.transport,
            &firmware,
            phy_sku,
            triggers,
            &calibrations,
        )?;
        self.forget();
        self.add_interface()?;
        Ok(Recovery::Done)
    }

    /// What the card held for the last firmware is gone with it.
    fn forget(&mut self) {
        let Self {
            transport: _,
            clock: _,
            asked: _,
            factory: _,
            interface,
            channel,
            bound,
            peer,
            queues,
            sequence,
            keys,
            pairwise,
            keyed,
            adaptation,
            visit,
            aid,
            awaited,
            beacon,
            arrival,
            scanning,
            shared,
            bluetooth,
            loud: _,
            strength,
            counts: _,
            unfit: _,
            latest,
            failed: _,
            lost,
            stuck: _,
            told: _,
            file: _,
            calibrated,
        } = self;
        *interface = Interface::new(interface.address);
        *channel = None;
        *bound = false;
        *peer = None;
        *queues = 0;
        *sequence = [0; 8];
        keys.clear();
        *pairwise = None;
        *keyed = None;
        *adaptation = None;
        *visit = Visit::None;
        *aid = 0;
        *awaited = None;
        *beacon = None;
        *arrival = Arrival::default();
        *scanning = false;
        *shared = wire::bluetooth_channel(None);
        *bluetooth = Bluetooth::default();
        *strength = None;
        *latest = None;
        *lost = false;
        *calibrated = None;
    }

    fn command(&mut self, id: u8, data: &[u8]) -> Result<Vec<u8>> {
        let result = command(&mut self.transport, id, data);
        self.vital(result)
    }

    /// `ADD_STA` of the AP, which answers with a status.
    fn station(&mut self, change: StationChange) -> Result<()> {
        let Some(peer) = &self.peer else {
            return Ok(());
        };
        let bytes = wire::peer(peer, change, self.queues);
        let answer = self.command(id::ADD_STA, &bytes)?;
        let result = added(&answer);
        self.vital(result)
    }

    fn context(&mut self) -> Result<()> {
        let bytes = self.interface.encode(Change::Modify);
        self.command(id::MAC_CONTEXT, &bytes).map(drop)
    }

    /// `iwl_mvm_enable_txq` of one of the peer's queues, then
    /// `iwl_mvm_sta_modify`'s mask of them.
    fn open_queue(&mut self, queue: u8, tid: u8, fifo: u8) -> Result<u16> {
        let result = self.transport.open(queue);
        let start = self.vital(result)?;
        let aggregates = queue >= FIRST_DATA_QUEUE;
        let bytes = wire::queue(true, queue, wire::AP, tid, fifo, aggregates, start);
        self.command(id::SCD_QUEUE_CFG, &bytes)?;
        self.queues |= 1 << queue;
        self.station(StationChange::Queues)?;
        Ok(start)
    }

    /// `iwl_mvm_add_sta`, with the rates of `rs_drv_rate_init` before
    /// association.
    fn add_peer(&mut self, address: Mac) -> Result<()> {
        self.peer = Some(Peer {
            address: address.0,
            ..Peer::default()
        });
        self.queues = 0;
        self.sequence = [0; 8];
        self.station(StationChange::Add)?;
        // `tid_to_mac80211_ac` of a management frame: voice.
        self.open_queue(MANAGEMENT_QUEUE, MANAGEMENT_TID, 3)?;
        let band = self.band();
        let reach = Reach {
            band,
            legacy: if band == Band::Ghz2 { 0xfff } else { 0xff },
            ht: None,
            vht: None,
            width: 0,
            short_gi: false,
        };
        let now = self.clock.now_us();
        self.adaptation = Some(Adaptation::new(reach, None, now));
        self.send_rates()
    }

    /// `iwl_mvm_rm_sta`.
    fn remove_peer(&mut self) -> Result<()> {
        if self.peer.is_none() {
            return Ok(());
        }
        // `ieee80211_flush_queues` of the farewell mac80211 just sent.
        let mut waited = 0;
        while waited < FAREWELL_US && self.transport.busy(MANAGEMENT_QUEUE) {
            let result = self
                .transport
                .card
                .wait(100)
                .and_then(|()| self.transport.look());
            self.vital(result)?;
            waited += 100;
        }
        self.station(StationChange::Drain(true))?;
        self.command(id::TXPATH_FLUSH, &wire::flush(self.queues))?;
        let open: Vec<u8> = (0..31)
            .filter(|queue| self.queues >> queue & 1 != 0)
            .collect();
        let mut waited = 0;
        while waited < DRAIN_US && open.iter().any(|&queue| self.transport.busy(queue)) {
            let result = self
                .transport
                .card
                .wait(100)
                .and_then(|()| self.transport.look());
            self.vital(result)?;
            waited += 100;
        }
        self.station(StationChange::Drain(false))?;
        for queue in open {
            let result = self.transport.close(queue);
            self.vital(result)?;
            let tid = if queue == MANAGEMENT_QUEUE {
                MANAGEMENT_TID
            } else {
                queue - FIRST_DATA_QUEUE
            };
            let bytes = wire::queue(false, queue, wire::AP, tid, 0, false, 0);
            self.command(id::SCD_QUEUE_CFG, &bytes)?;
        }
        self.command(id::REMOVE_STA, &wire::remove_station(wire::AP))?;
        self.peer = None;
        self.queues = 0;
        // The firmware's next station starts at full power.
        self.bluetooth.quiet = false;
        self.adaptation = None;
        self.keys.clear();
        self.pairwise = None;
        self.keyed = None;
        Ok(())
    }

    /// `iwl_mvm_send_lq_cmd`.
    fn send_rates(&mut self) -> Result<()> {
        let Some(adaptation) = &self.adaptation else {
            return Ok(());
        };
        let bytes = wire::link_quality(
            &adaptation.table(),
            adaptation.delimiter(),
            adaptation.color(),
        );
        self.command(id::LINK_QUALITY, &bytes).map(drop)
    }

    fn band(&self) -> Band {
        self.channel
            .map_or(Band::Ghz2, |channel| channel.control.band)
    }

    /// `iwl_mvm_stop_session_protection`.
    fn leave(&mut self) -> Result<()> {
        if let Visit::Asked { unique, .. } | Visit::Here { unique, .. } =
            core::mem::replace(&mut self.visit, Visit::None)
            && unique != 0
        {
            self.command(id::TIME_EVENT, &wire::end_visit(unique))?;
        }
        Ok(())
    }

    /// `iwl_mvm_protect_session`.
    fn stay(&mut self, length: u32, left: u64) -> Result<()> {
        let now = self.clock.now_us();
        match self.visit {
            Visit::Asked { by, .. } if now < by => return Ok(()),
            Visit::Here { until, .. } if now + left < until => return Ok(()),
            _ => {}
        }
        self.leave()?;
        let answer = self.command(id::TIME_EVENT, &wire::begin_visit(length))?;
        // `iwl_time_event_resp`: status, id, unique_id, id_and_color. Like
        // Linux, go by its number alone: a stay the firmware could not place
        // is told by its notice, and the frame leaves without one.
        let unique = word(&answer, 8).unwrap_or(0);
        self.visit = Visit::Asked {
            unique,
            by: now + VISIT_WAIT_US,
            length,
        };
        Ok(())
    }

    /// `iwl_mvm_te_handle_notif`.
    fn visited(&mut self, notice: &Notice) {
        let (Some(unique), Some(action), Some(status)) = (
            word(&notice.data, 8),
            word(&notice.data, 16),
            word(&notice.data, 20),
        ) else {
            return;
        };
        let (ours, until) = match self.visit {
            Visit::None => return,
            Visit::Asked { unique, length, .. } => {
                (unique, self.clock.now_us() + u64::from(length) * 1024)
            }
            Visit::Here { unique, until } => (unique, until),
        };
        if ours != unique {
            return;
        }
        // TE_V2_NOTIF_HOST_EVENT_END, or a start that failed.
        self.visit = if action & 2 != 0 || status == 0 {
            Visit::None
        } else {
            Visit::Here { unique, until }
        };
    }

    /// `BSS_CHANGED_ASSOC`, once a beacon says when the DTIMs come.
    fn associate(&mut self) -> Result<()> {
        let (Some(awaited), Some((beacon, at))) = (self.awaited, self.beacon) else {
            return Ok(());
        };
        if self.clock.now_us().saturating_sub(at) > BEACON_US {
            return Ok(());
        }
        self.awaited = None;
        self.interface.link = Some(Association {
            aid: awaited.aid,
            interval: awaited.interval,
            dtim_period: awaited.dtim_period,
            beacon,
        });
        self.context()?;
        self.command(id::TIME_QUOTA, &wire::quota(true))?;
        let fast = self.interface.high_throughput;
        self.command(id::SMART_FIFO, &wire::smart_fifo(Some(fast)))?;
        if let Some(bssid) = self.interface.bssid {
            self.command(id::MULTICAST_FILTER, &wire::every_group(bssid))?;
        }
        // POWER_KEEP_ALIVE_PERIOD_SEC, or three DTIMs.
        let dtim = u32::from(awaited.dtim_period.max(1)) * u32::from(awaited.interval);
        let keep_alive = (3 * dtim).div_ceil(1000).min(u16::MAX.into()) as u16;
        self.command(id::MAC_POWER, &wire::mac_power(keep_alive))?;
        self.share()?;
        self.leave()
    }

    /// `iwl_mvm_bt_coex_notif_handle` for the one channel in use: Bluetooth,
    /// on the same card, keeps clear of it.
    fn share(&mut self) -> Result<()> {
        let bytes = wire::bluetooth_channel(self.channel.as_ref().filter(|_| self.bound));
        if self.shared == bytes {
            return Ok(());
        }
        self.command(id::BT_COEX_CI, &bytes)?;
        self.shared = bytes;
        Ok(())
    }

    /// `iwl_mvm_bt_notif_per_link` and `iwl_mvm_bt_rssi_event`: close to the
    /// AP, frames go at less power while Bluetooth is awake, so that it need
    /// not cut them to receive.
    fn soften(&mut self) -> Result<()> {
        if self.peer.is_none() {
            return Ok(());
        }
        let now = self.clock.now_us();
        let steady = self
            .keyed
            .is_some_and(|at| now.saturating_sub(at) >= STEADY_US);
        // BT_OFF and BT_COEX_LOOSE_LUT.
        let shares = steady
            && self.interface.link.is_some()
            && self.bound
            && self.band() == Band::Ghz2
            && self.bluetooth.activity != 0
            && self.bluetooth.table != 1;
        // IWL_MVM_BT_COEX_EN_RED_TXP_THRESH and ..._DIS_RED_TXP_THRESH.
        let quiet = match self.strength {
            Some(strength) if shares && strength > -62 * 16 => true,
            Some(strength) if shares && strength >= -65 * 16 => self.bluetooth.quiet,
            _ => false,
        };
        if quiet != self.bluetooth.quiet && !self.loud {
            // Set until the answer came: a firmware that fails on it would
            // fail again after each start.
            self.loud = true;
            self.command(id::BT_REDUCED_POWER, &wire::quiet(quiet))?;
            self.loud = false;
            self.bluetooth.quiet = quiet;
        }
        Ok(())
    }

    /// `BSS_CHANGED_ASSOC` of a link that ended.
    fn dissociate(&mut self) -> Result<()> {
        self.leave()?;
        self.remove_peer()?;
        let linked = self.interface.link.take().is_some();
        self.interface = Interface::new(self.interface.address);
        self.awaited = None;
        self.beacon = None;
        self.strength = None;
        self.aid = 0;
        self.context()?;
        if linked {
            self.command(id::SMART_FIFO, &wire::smart_fifo(None))?;
            self.command(id::MAC_POWER, &wire::mac_power(0))?;
            self.command(id::TIME_QUOTA, &wire::quota(false))?;
        }
        Ok(())
    }

    fn sent(&mut self, sent: Sent, sink: &mut dyn FnMut(Incoming)) -> Result<()> {
        let end = if sent.outcome.acknowledged { 3 } else { 4 };
        self.counts[end] = self.counts[end].wrapping_add(1);
        if !sent.outcome.acknowledged {
            self.failed = Some((sent.outcome.status, sent.outcome.rate));
            let cut = u32::from(sent.outcome.blocked());
            self.bluetooth.cut = self.bluetooth.cut.wrapping_add(cut);
        }
        if let Some(number) = sent.report {
            sink(Incoming::Report(Report::Transmitted {
                number,
                acknowledged: sent.outcome.acknowledged,
            }));
        }
        if sent.queue >= FIRST_DATA_QUEUE
            && let Some(adaptation) = &mut self.adaptation
            && adaptation.record(
                Passage {
                    retries: sent.outcome.retries,
                    acknowledged: sent.outcome.acknowledged,
                    blocked: sent.outcome.blocked(),
                    color: sent.outcome.color,
                },
                self.clock.now_us(),
            )
        {
            self.send_rates()?;
        }
        Ok(())
    }

    fn heard(&mut self, data: &[u8], sink: &mut dyn FnMut(Incoming)) {
        let (frame, decrypted) = match wire::received(data) {
            Ok(taken) => taken,
            Err(unfit) => {
                let count = &mut self.unfit[usize::from(unfit == Unfit::Altered)];
                *count = count.wrapping_add(1);
                return;
            }
        };
        self.counts[2] = self.counts[2].wrapping_add(1);
        let arrival = self.arrival;
        // The link's own data, not its beacons.
        if decrypted {
            self.latest = Some((arrival.signal_dbm.unwrap_or(0), arrival.rate));
        }
        if let Some((bssid, tsf, dtim_count, _)) = wire::beacon(frame)
            && self.interface.bssid == Some(bssid)
        {
            let time = BeaconTime {
                tsf,
                device: arrival.device,
                dtim_count,
            };
            self.beacon = Some((time, self.clock.now_us()));
            if let Some(signal) = arrival.signal_dbm {
                let signal = i32::from(signal) * 16;
                let mean = self.strength.unwrap_or(signal);
                self.strength = Some(mean + (signal - mean) / 8);
            }
        }
        let band = if arrival.band_2ghz {
            Band::Ghz2
        } else {
            Band::Ghz5
        };
        sink(Incoming::Frame(Received {
            bytes: frame.to_vec(),
            tsf: arrival.tsf as u32,
            decrypted,
            icv_error: false,
            signal_dbm: arrival.signal_dbm,
            channel: Some((band, arrival.channel)),
        }));
    }

    fn notice(&mut self, notice: &Notice, sink: &mut dyn FnMut(Incoming)) {
        if notice.group != 0 {
            return;
        }
        match notice.command {
            id::RX_PHY => {
                if let Some(arrival) = Arrival::parse(&notice.data) {
                    self.arrival = arrival;
                }
            }
            id::RX_MPDU => self.heard(&notice.data, sink),
            id::TIME_EVENT_NOTICE => self.visited(notice),
            id::BT_PROFILE => {
                self.bluetooth.table = word(&notice.data, 24).unwrap_or(0);
                self.bluetooth.activity = word(&notice.data, 32).unwrap_or(0);
                self.bluetooth.notices = self.bluetooth.notices.wrapping_add(1);
            }
            id::SCAN_COMPLETE if self.scanning => {
                self.scanning = false;
                self.counts[1] = self.counts[1].wrapping_add(1);
                // IWL_SCAN_OFFLOAD_COMPLETED.
                sink(Incoming::Scanned(match notice.data.get(2) {
                    Some(1) => Outcome::Completed,
                    _ => Outcome::Aborted,
                }));
            }
            _ => {}
        }
    }
}

/// `ADD_STA_SUCCESS`.
fn added(answer: &[u8]) -> Result<()> {
    match word(answer, 0).map(|status| status & 0xff) {
        Some(1) => Ok(()),
        status => Err(format!("the firmware took no station (status {status:?})")),
    }
}

/// `iwl_mvm_ack_rates`: the rates an acknowledgement may come at, of the
/// basic ones, CCK's and OFDM's.
fn acknowledgement_rates(band: Band, basic: u16) -> (u8, u8) {
    let (cck, ofdm) = if band == Band::Ghz2 {
        (basic as u8 & 0xf, (basic >> 4) as u8)
    } else {
        (0, basic as u8)
    };
    let lowest = |rates: u8| rates.trailing_zeros();
    // 6 Mb/s always, and of 12 and 24 those under the lowest basic one.
    let mut ofdm_all = ofdm | 1;
    for mandatory in [4, 2] {
        if mandatory < lowest(ofdm) {
            ofdm_all |= 1 << mandatory;
        }
    }
    let mut cck_all = cck | 1;
    for slower in 1..4 {
        if slower < lowest(cck) {
            cck_all |= 1 << slower;
        }
    }
    (cck_all, ofdm_all)
}

/// `iwl_mvm_mac_ctxt_cmd_common`'s protection of an HT BSS and of one with
/// 802.11b stations.
fn protection(context: &AssociationContext) -> u32 {
    let mut flags = 0;
    // An ERP element's Use_Protection.
    let mut rest = &context.beacon().elements[..];
    while let [id, length, tail @ ..] = rest {
        let Some(body) = tail.get(..usize::from(*length)) else {
            break;
        };
        if *id == 42 && body.first().is_some_and(|erp| erp & 2 != 0) {
            flags |= 1 << 3;
        }
        rest = &tail[usize::from(*length)..];
    }
    const HT: u32 = (1 << 23) | (1 << 24);
    if context.negotiated().ht.is_some()
        && let Some(operation) = &context.operations().ht
    {
        flags |= match operation.protection & 3 {
            1 | 3 => HT,
            2 if context.negotiated().width != Width::Mhz20 => HT,
            _ => 0,
        };
    }
    flags
}

/// `iwl_mvm_bt_coex_tx_prio`, on 2.4 GHz alone.
fn priority(band: Band, control: u8, tid: Option<u8>, handshake: bool) -> u8 {
    if band != Band::Ghz2 {
        return 0;
    }
    match (control & 0x0c, tid) {
        _ if handshake => 3,
        // A disassociation waits for Bluetooth.
        (0, _) => {
            if control == 0xa0 {
                0
            } else {
                3
            }
        }
        (_, Some(1 | 2)) => 0,
        (_, Some(4 | 5)) => 2,
        (_, Some(6 | 7)) => 3,
        (_, Some(_)) => 1,
        (_, None) => 0,
    }
}

/// The single-stream capabilities of `iwl3165_2ac_cfg`, as elements.
fn capabilities(band: Band) -> Vec<u8> {
    // SGI 20, one RX STBC stream, 40 MHz, DSSS/CCK in it, SGI 40, SM power
    // save off; an A-MSDU of 3839 bytes, within one receive buffer.
    let ht: u16 = (1 << 5) | (1 << 8) | (1 << 1) | (1 << 12) | (1 << 6) | (3 << 2);
    let mut elements = alloc::vec![45, 26];
    elements.extend_from_slice(&ht.to_le_bytes());
    // IEEE80211_HT_MAX_AMPDU_64K and IEEE80211_HT_MPDU_DENSITY_4.
    elements.push(3 | (5 << 2));
    elements.extend_from_slice(&[0xff, 0, 0, 0, 1, 0, 0, 0, 0, 0]);
    elements.extend_from_slice(&150u16.to_le_bytes());
    elements.extend_from_slice(&[1, 0, 0, 0]);
    elements.extend_from_slice(&[0; 7]);
    // mac80211's `ext_capa`: operating mode notifications.
    elements.extend_from_slice(&[127, 8, 0, 0, 0, 0, 0, 0, 0, 0x40]);
    if band == Band::Ghz5 {
        // MPDU 3895, SGI 80, one RX STBC stream, the largest A-MPDU, and a
        // fixed antenna.
        let vht: u32 = (1 << 5) | (1 << 8) | (7 << 23) | (1 << 29);
        elements.extend_from_slice(&[191, 12]);
        elements.extend_from_slice(&vht.to_le_bytes());
        for _ in 0..2 {
            // MCS 0-9 on one stream, and 390 Mb/s.
            elements.extend_from_slice(&0xfffeu16.to_le_bytes());
            elements.extend_from_slice(&390u16.to_le_bytes());
        }
    }
    elements
}

/// Whether `body`, an LLC payload, carries an EAPOL frame.
fn handshake(body: &[u8]) -> bool {
    body.starts_with(&[0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e])
}

impl<Q: BootIo> Device for Radio<Q> {
    const NAME: &'static str = "iwlmvm";
    /// Every data frame goes alone until this driver runs the firmware's
    /// transmit Block Ack.
    const AGGREGATES: bool = false;
    const RETURNS_AT_ONCE: bool = true;
    /// A phone's hotspot was silent for up to 5 s and still knew the station.
    const PATIENCE_US: u64 = 5_000_000;
    const STAYS_FOR_EXCHANGES: bool = true;
    const HEEDS_AP_COUNTRY: bool = true;
    /// An idle keeper scans every 30 s, cfg80211's own expiry, so one missed
    /// answer took a network off the guest's list. This outlasts two.
    const BSS_EXPIRY_US: u64 = 75_000_000;

    fn capabilities(band: Band) -> Vec<u8> {
        capabilities(band)
    }

    fn restrict(&self, channel: Channel, flags: u32) -> Option<u32> {
        self.factory.restrict(channel, flags)
    }

    fn adapt_rates(&mut self, context: &AssociationContext, info: RateInfo) -> Result<()> {
        let negotiated = context.negotiated();
        let band = context.channel().band;
        let ht = negotiated.ht.as_ref();
        let vht = negotiated.vht.as_ref();
        let (cck, ofdm) = acknowledgement_rates(band, negotiated.legacy.basic);
        self.interface.cck = cck;
        self.interface.ofdm = ofdm;
        self.interface.short_preamble =
            band == Band::Ghz2 && context.beacon().capabilities & (1 << 5) != 0;
        self.interface.protection = protection(context);
        self.interface.high_throughput = ht.is_some();
        // VHT_CAP's A-MPDU exponent, or HT's.
        let aggregate = vht
            .map(|vht| (vht.capability >> 23) as u8 & 7)
            .or(ht.map(|ht| ht.peer_ampdu_base_exponent & 3));
        let peer = Peer {
            address: context.bssid().0,
            aid: context.response().aid & 0x7ff,
            width: ht.map(|_| info.width),
            aggregate: aggregate.unwrap_or(0),
            density: ht.map_or(0, |ht| ht.peer_mpdu_spacing & 7),
        };
        if self.peer.is_some() && self.peer != Some(peer) {
            self.peer = Some(peer);
            self.station(StationChange::Update)?;
        }
        let reach = Reach {
            band,
            legacy: negotiated.legacy.supported,
            ht: ht.map(|ht| ht.peer_rx_mcs[0]).filter(|map| *map != 0),
            vht: vht
                .map(|vht| match vht.mcs.rx & 3 {
                    0 => 0x0ff,
                    1 => 0x1ff,
                    2 => 0x3ff,
                    _ => 0,
                })
                .filter(|map| *map != 0),
            width: info.width,
            short_gi: info.short_gi,
        };
        if self.adaptation.as_ref().map(Adaptation::reach) == Some(&reach) {
            return Ok(());
        }
        let now = self.clock.now_us();
        let next = Adaptation::new(reach, self.adaptation.as_ref(), now);
        self.adaptation = Some(next);
        self.send_rates()
    }

    fn begin_scan(&mut self, plan: &ScanPlan<'_>) -> Result<bool> {
        // `ieee80211_build_preq_ies`: the firmware writes the channel into a
        // DS element, which follows the rates.
        let split = {
            let elements = &plan.elements_2ghz;
            let mut at = 0;
            while let Some(&[id, length]) = elements.get(at..at + 2)
                && matches!(id, 1 | 50)
            {
                at += 2 + usize::from(length);
            }
            at.min(elements.len())
        };
        let mut elements_2ghz = plan.elements_2ghz.clone();
        elements_2ghz.splice(split..split, [3, 1, 0]);
        let names = &plan.names[..plan.names.len().min(wire::SCAN_SSIDS)];
        let scan = wire::Scan {
            channels: plan.channels,
            names,
            address: self.interface.address,
            associated: self.interface.link.is_some(),
            elements: [&elements_2ghz, &plan.elements_5ghz, plan.elements],
        };
        let Some(bytes) = scan.encode() else {
            return Err(String::from("a scan this firmware does not take"));
        };
        self.command(id::SCAN, &bytes)?;
        self.scanning = true;
        self.counts[0] = self.counts[0].wrapping_add(1);
        Ok(true)
    }

    fn set_block_ack(&mut self, tid: u8, start: Option<u16>) -> Result<bool> {
        let Some(peer) = &self.peer else {
            return Ok(false);
        };
        let change = match start {
            Some(start) => StationChange::Agree { tid, start },
            None => StationChange::Dismiss { tid },
        };
        let bytes = wire::peer(peer, change, self.queues);
        let answer = self.command(id::ADD_STA, &bytes)?;
        Ok(added(&answer).is_ok())
    }

    /// `iwl_mvm_phy_ctxt_changed`, with the interface bound to it.
    fn tune(&mut self, definition: &ChannelDefinition, _: bool, eirp_mbm: i32) -> Result<()> {
        if self.channel.as_ref() != Some(definition) {
            let change = if self.channel.is_some() {
                Change::Modify
            } else {
                Change::Add
            };
            // Linux takes the interface off a channel it leaves for a join.
            if self.bound && self.peer.is_none() {
                self.command(id::BINDING, &wire::binding(Change::Remove))?;
                self.bound = false;
            }
            self.command(id::PHY_CONTEXT, &wire::phy_context(change, 0, definition))?;
            self.channel = Some(*definition);
        }
        if !self.bound {
            self.command(id::BINDING, &wire::binding(Change::Add))?;
            self.bound = true;
        }
        let eighths = (eirp_mbm.max(0) * 8 / 100).min(0x7fff) as u16;
        self.command(id::TX_POWER, &wire::transmit_power(eighths))?;
        // A link that moves: Bluetooth keeps clear of the channel it is on.
        if self.interface.link.is_some() {
            self.share()?;
        }
        Ok(())
    }

    fn prepare_transmit(&mut self) -> Result<()> {
        if self.interface.link.is_some() {
            return Ok(());
        }
        self.stay(VISIT_TU, VISIT_LEFT_US)
    }

    fn prepare_exchange(&mut self) -> Result<()> {
        self.stay(EXCHANGE_TU, EXCHANGE_LEFT_US)
    }

    fn ready(&self) -> bool {
        match self.visit {
            Visit::Asked { by, .. } => self.clock.now_us() >= by,
            _ => true,
        }
    }

    fn transmit(&mut self, _: Queue, packet: &Packet, mpdu: &[u8]) -> Result<bool> {
        if self.lost {
            return Err(String::from("the card is stopped"));
        }
        let Some(&[control, flags]) = mpdu.first_chunk::<2>() else {
            return Err(String::from("a frame without a header"));
        };
        // Nothing but a scan leaves without an AP to go to.
        if self.peer.is_none() || mpdu.len() < 24 {
            return Ok(true);
        }
        let data = control & 0x0c == 0x08;
        let qos = data && control & 0x80 != 0;
        let header = 24 + if qos { 2 } else { 0 };
        if mpdu.len() < header {
            return Err(String::from("a frame shorter than its header"));
        }
        // A QoS null frame goes with the unnumbered ones, as mac80211 has it.
        let tid = (qos && control & 0x40 == 0).then(|| mpdu[24] & 7);
        let queue = tid.map_or(MANAGEMENT_QUEUE, |tid| FIRST_DATA_QUEUE + tid);
        if let Some(tid) = tid
            && !self.transport.is_open(queue)
        {
            // `tid_to_mac80211_ac`, then its FIFO.
            let fifo = [1, 0, 0, 1, 2, 2, 3, 3][usize::from(tid)];
            let start = self.open_queue(queue, tid, fifo)?;
            self.sequence[usize::from(tid)] = start;
        }
        if !self.transport.room(queue) {
            return Ok(false);
        }
        let encrypts = data && flags & 0x40 != 0 && packet.security == CCMP;
        let key = match (&self.pairwise, encrypts) {
            (_, false) => None,
            (Some(key), true) => Some(&**key),
            (None, true) => return Err(String::from("an encrypted frame without a key")),
        };
        let body = header + if key.is_some() { 8 } else { 0 };
        let handshake = data && mpdu.get(body..).is_some_and(handshake);
        let band = self.band();
        let mut frame = mpdu.to_vec();
        if let Some(tid) = tid {
            // The scheduler wants a frame's number to be its place.
            let number = self.sequence[usize::from(tid)];
            debug_assert_eq!(self.transport.place(queue), Ok(number as u8));
            frame[22..24].copy_from_slice(&(number << 4).to_le_bytes());
            self.sequence[usize::from(tid)] = (number + 1) & 0xfff;
        }
        // DESC_RATE numbers the legacy rates from 1 Mb/s on either band.
        let fixed = (!data || handshake).then(|| {
            let index = usize::from(packet.rate.min(11));
            match (&self.adaptation, band) {
                // The slowest the AP takes, which need not be 1 Mb/s.
                (Some(adaptation), _) if handshake => adaptation.reach().slowest(),
                (_, Band::Ghz2) => rates::legacy(band, index, wire::ANTENNA_A),
                _ => rates::legacy(band, index.saturating_sub(4), wire::ANTENNA_A),
            }
        });
        let transmission = Transmission {
            frame: &frame,
            header,
            key,
            rate: fixed,
            priority: priority(band, control, tid, handshake),
            // PM_FRAME_ASSOC, PM_FRAME_MGMT and PM_FRAME_NONE.
            pm_timeout: match control {
                0x00 | 0x20 => 3,
                _ if !data || handshake => 2,
                _ => 0,
            },
            numbered: tid.is_none(),
            tid: tid.unwrap_or(if data { 0 } else { MANAGEMENT_TID }),
        };
        let result = self.transport.transmit(queue, &transmission, packet.report);
        self.vital(result)?;
        Ok(true)
    }

    fn receive(&mut self, sink: &mut dyn FnMut(Incoming)) -> Result<()> {
        if self.lost {
            return Err(String::from("the card is stopped"));
        }
        let now = self.clock.now_us();
        let result = if now.saturating_sub(self.asked) >= ASK_US {
            self.asked = now;
            self.transport.look()
        } else {
            self.transport.glance()
        };
        self.vital(result)?;
        while let Some(event) = self.transport.next_event() {
            match event {
                Event::Sent(sent) => self.sent(sent, sink)?,
                Event::Notice(notice) => self.notice(&notice, sink),
            }
        }
        if self.awaited.is_some() {
            self.associate()?;
            // Hold the channel while the AP's beacon is still to come.
            if self.awaited.is_some() {
                self.stay(VISIT_TU, VISIT_LEFT_US)?;
            }
        }
        self.soften()
    }

    /// Nothing of `rtw_h2c`: each operation here sends its own commands.
    fn command(&mut self, _: (u32, u32)) -> Result<()> {
        Ok(())
    }

    fn set_port(&mut self, bssid: Mac, aid: u16, linked: bool) -> Result<()> {
        if bssid == Mac([0; 6]) {
            return self.dissociate();
        }
        if linked {
            self.aid = aid;
            return self.context();
        }
        if self.peer.is_some() {
            self.remove_peer()?;
        }
        self.interface.bssid = Some(bssid);
        self.beacon = None;
        self.strength = None;
        self.context()?;
        self.add_peer(bssid)
    }

    /// The firmware passes the BSS's own beacons by the MAC context.
    fn filter_beacons(&mut self, _: bool) -> Result<()> {
        Ok(())
    }

    fn set_edca(&mut self, edca: &[AccessCategory; 4], short_slot: bool) -> Result<()> {
        self.interface.edca = Some(*edca);
        self.interface.short_slot = short_slot;
        self.context()
    }

    fn write_key(&mut self, key: &CamKey<'_>) -> Result<()> {
        if key.kind != AES {
            return Err(String::from("a TKIP group key"));
        }
        if self.peer.is_none() {
            return Err(String::from("a key without a peer"));
        }
        // `ieee80211_key_replace` takes the old one out first.
        self.clear_key(key.entry)?;
        let bytes = wire::key(
            key.entry,
            key.index,
            key.group,
            key.protects_management,
            Some(key.material),
        );
        let answer = self.command(id::ADD_STA_KEY, &bytes)?;
        let result = added(&answer);
        self.vital(result)?;
        self.keys.retain(|held| held.entry != key.entry);
        self.keys.push(HeldKey {
            entry: key.entry,
            index: key.index,
            group: key.group,
        });
        if !key.group {
            self.pairwise = Some(Zeroizing::new(*key.material));
            self.keyed.get_or_insert(self.clock.now_us());
        }
        Ok(())
    }

    fn clear_key(&mut self, entry: u8) -> Result<()> {
        let Some(at) = self.keys.iter().position(|held| held.entry == entry) else {
            return Ok(());
        };
        let held = self.keys.swap_remove(at);
        if !held.group {
            self.pairwise = None;
        }
        if self.peer.is_some() {
            let bytes = wire::key(held.entry, held.index, held.group, false, None);
            self.command(id::ADD_STA_KEY, &bytes)?;
        }
        Ok(())
    }

    fn set_beacon(&mut self, interval_tu: u16, dtim_period: u8) -> Result<()> {
        self.awaited = Some(Awaited {
            aid: self.aid,
            interval: interval_tu,
            dtim_period,
        });
        self.associate()
    }

    fn limitation(&mut self) -> Option<&'static str> {
        (!core::mem::replace(&mut self.told, true))
            .then_some("transmit aggregation, so uploads stay slow")
    }

    fn diagnostic(&self) -> Option<String> {
        let [asked, ended, heard, acknowledged, unanswered] = self.counts;
        let waiting = self.transport.waiting();
        let rate = self.adaptation.as_ref().map_or(0, |a| a.table()[0]);
        let failed = self.failed.unwrap_or_default();
        let latest = self.latest.unwrap_or_default();
        Some(format!(
            "iwlmvm scans={ended}/{asked} heard={heard} damaged={} altered={} \
             latest={}dBm@{:#x} acknowledged={acknowledged} unanswered={unanswered} last_failure={:#x}@{:#x} rate={rate:#x} waiting={waiting:?} \
             bluetooth={}/{}/{} cut={} quiet={} channel={} lost={}",
            self.unfit[0],
            self.unfit[1],
            latest.0,
            latest.1,
            failed.0,
            failed.1,
            self.bluetooth.activity,
            self.bluetooth.table,
            self.bluetooth.notices,
            self.bluetooth.cut,
            self.bluetooth.quiet,
            self.channel.map_or(0, |at| at.control.number),
            self.lost,
        ))
    }

    fn lost(&self) -> bool {
        self.lost
    }

    fn recoverable(&self) -> bool {
        self.file.is_some() && !self.stuck
    }

    /// `iwl_mvm_nic_restart`: the firmware failed or answers no more, and
    /// mac80211 starts it over.
    fn recover(&mut self) -> Result<Recovery> {
        self.restart().map_err(|error| {
            if self.lost {
                let error = self.transport.explain(error);
                return self.halt(error);
            }
            // The interface's command failed, which stopped the card.
            error
        })
    }
}
