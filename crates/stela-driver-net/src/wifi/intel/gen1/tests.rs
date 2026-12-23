// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2026 Stela contributors
//! The driver against a model of the card: its registers, its SRAM, the
//! engines that read and write the host's memory, a firmware that answers in
//! the layouts of `fw/api`, and an AP on the air.
use super::{
    super::{
        boot::BootIo,
        dma::tests::Source,
        firmware::{Firmware, ImageKind},
        policy::tests::regdb,
        power::{AccessError, Csr},
    },
    nvm::CHANNELS,
    radio::Radio,
    rates::{Adaptation, Passage, Reach, legacy},
    wire::{self, half, word},
};
use crate::{
    Clock, Link, Mac,
    bus::dma::{
        mapping::{Direction, DmaDomain, DmaError, DomainMapping},
        memory::{CacheAttribute, CpuMapping},
        pages::DmaPages,
    },
    wifi::{
        Band, Channel,
        connection::{keeper::Radio as _, security::Security},
        network::{Network, Secret},
        realtek::station::{
            Rtl8822c, Wifi,
            tests::{AP, FixedEntropy, HT, LOCAL, RSN, SSID, WMM, data, eapol, ip, management},
        },
        sae::{self, Derivation, Exchange},
        station::{Phase, operations::ChannelDefinition, phy::Width},
        supplicant::tests::Authenticator,
    },
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{cell::RefCell, ops::Range};
use std::sync::Mutex;
use zeroize::Zeroizing;
extern crate std;

const CLOCK: Clock = Clock {
    ticks_per_microsecond: 1_000,
};
const PASSPHRASE: &[u8] = b"correct horse";
/// A phone's WPA2 and WPA3 hotspot: PSK and SAE, management frame protection
/// offered.
const RSN_BOTH: [u8; 26] = [
    48, 24, 1, 0, 0, 0x0f, 0xac, 4, 1, 0, 0, 0x0f, 0xac, 4, 2, 0, 0, 0x0f, 0xac, 2, 0, 0x0f, 0xac,
    8, 0x80, 0,
];
/// The AP's IGTK, key ID 4, for its handshake's third message.
const IGTK_KDE: [u8; 30] = [
    0xdd, 28, 0, 0x0f, 0xac, 9, 4, 0, 9, 0, 0, 0, 0, 0, 0x77, 0x77, 0x77, 0x77, 0x77, 0x77, 0x77,
    0x77, 0x77, 0x77, 0x77, 0x77, 0x77, 0x77, 0x77, 0x77,
];
const SCD_BASE: u32 = 0x00a8_0000;
const ERROR_TABLE: u32 = 0x0080_8000;
/// The country's rules, France's 2.4 GHz and its first 5 GHz channels.
const RULES: [(u32, u32, u8, u16); 2] = [
    (2_402_000, 2_482_000, 0, 2000),
    (5_170_000, 5_250_000, 0, 2300),
];

/// The host's memory as the card sees it, each mapping far from the others.
#[derive(Default)]
struct Bus(Mutex<Mappings>);

#[derive(Default)]
struct Mappings {
    next: u64,
    live: BTreeMap<u64, (u64, CpuMapping)>,
}

const SPACING: u64 = 0x100_0000;

impl Bus {
    fn with<T>(&self, address: u64, bytes: usize, work: impl FnOnce(*mut u8) -> T) -> T {
        let mappings = self.0.lock().unwrap();
        let (_, cpu) = mappings
            .live
            .get(&(address / SPACING * SPACING))
            .unwrap_or_else(|| panic!("the card reached {address:#x}, which nothing maps"));
        work(
            cpu.address((address % SPACING) as usize, bytes)
                .unwrap()
                .as_ptr(),
        )
    }
    fn read(&self, address: u64, bytes: usize) -> Vec<u8> {
        self.with(address, bytes, |pointer| {
            // SAFETY: a live mapping of model memory, checked for the range,
            // that nothing writes meanwhile.
            unsafe { core::slice::from_raw_parts(pointer, bytes) }.to_vec()
        })
    }
    fn write(&self, address: u64, data: &[u8]) {
        self.with(address, data.len(), |pointer| {
            // SAFETY: as in `read`.
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len()) }
        });
    }
}

// SAFETY: a synchronous model domain over kept memory.
unsafe impl DmaDomain for Bus {
    unsafe fn map(
        &self,
        pages: &DmaPages,
        _: Direction,
        limit: u64,
    ) -> Result<DomainMapping, DmaError> {
        let pages = pages.as_single().ok_or(DmaError::MappingFailed)?;
        let mut mappings = self.0.lock().unwrap();
        mappings.next += 1;
        let id = mappings.next;
        let address = id * SPACING;
        assert!(address + pages.bytes() as u64 <= limit);
        let cpu = pages.cpu_mapping(CacheAttribute::WriteBack).unwrap();
        mappings.live.insert(address, (id, cpu));
        Ok(DomainMapping {
            id,
            address,
            bytes: pages.bytes(),
        })
    }
    unsafe fn unmap(&self, mapping: DomainMapping) -> Result<(), DmaError> {
        let gone = self.0.lock().unwrap().live.remove(&mapping.address);
        assert!(gone.is_some());
        Ok(())
    }
    unsafe fn sync_for_device(
        &self,
        _: DomainMapping,
        _: Range<usize>,
        _: Direction,
    ) -> Result<(), DmaError> {
        Ok(())
    }
    unsafe fn sync_for_cpu(
        &self,
        _: DomainMapping,
        _: Range<usize>,
        _: Direction,
    ) -> Result<(), DmaError> {
        Ok(())
    }
}

/// An image as the model expects it in SRAM, by what runs from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Running {
    Nothing,
    Init,
    Runtime,
}

/// A frame the card was given.
#[derive(Clone, Debug)]
struct Taken {
    queue: u8,
    command: Vec<u8>,
    frame: Vec<u8>,
}

impl Taken {
    fn flags(&self) -> u32 {
        word(&self.command, 8).unwrap()
    }
    fn rate(&self) -> u32 {
        word(&self.command, 16).unwrap()
    }
}

/// Where an image's sections go, and what they hold.
type Sections = Vec<(u32, Vec<u8>)>;

struct Board {
    bus: Arc<Bus>,
    registers: BTreeMap<u32, u32>,
    prph: BTreeMap<u32, u32>,
    sram: BTreeMap<u32, u32>,
    /// The images' first section, which tells which one was loaded.
    images: [(Running, Sections); 2],
    running: Running,
    receive: u32,
    /// The descriptor each queue stands at.
    at: [u8; 32],
    commands: Vec<(Running, u8, u8, Vec<u8>)>,
    taken: Vec<Taken>,
    /// Frames for the station, held until it is on the AP's channel.
    air: VecDeque<(Vec<u8>, bool)>,
    channel: u16,
    /// The channel and the time the PHY and the interface are given.
    phy: u16,
    associated: bool,
    visit: bool,
    /// The stay asked for: when it begins, when it ends, and how long the
    /// firmware takes to begin one.
    stay_at: Option<(u64, u64)>,
    stay_until: u64,
    delay: u64,
    /// The AP takes SAE beside its PSK, and its side of an exchange.
    sae: bool,
    /// It takes them by hash-to-element, as an iPhone does, whose RSNXE says so.
    h2e: bool,
    /// The AP forgot the station: it acknowledges what comes, answers nothing
    /// and, `rude`, tells it to go without a key.
    forgot: bool,
    rude: bool,
    /// What the AP answers an SAE frame with, and when: a phone takes its
    /// time.
    thinks: u64,
    answer: Option<(u64, Vec<u8>)>,
    /// The country the AP names.
    names: Option<[u8; 2]>,
    /// The channel the AP's beacons say it moves to, and in how many of them.
    moves: Option<[u8; 2]>,
    /// What the AP sends on the heels of its association response.
    prompt: Vec<Vec<u8>>,
    /// The channel of the network's other AP, which is heard and never
    /// answers.
    deaf: Option<u16>,
    exchange: Option<(Exchange, sae::Frame)>,
    /// The status a stay on the channel is answered with.
    stay: u8,
    /// Registers read since the start, each of which a sleeping link delays.
    reads: usize,
    /// Every frame fails this many times first.
    retries: u8,
    /// How far under a milliwatt the AP is heard, in dB.
    signal: u8,
    /// The AP is out of reach: nothing of it is heard or answered.
    quiet: bool,
    radio_off: bool,
    /// The command the firmware crashes on.
    crash: Option<u8>,
    /// The card never confirms that it stopped.
    stubborn: bool,
    resets: usize,
    stops: usize,
    device_time: u32,
}

/// An `iwl_rx_phy_info` of a frame on `channel`.
fn arrival(channel: u16, device: u32) -> Vec<u8> {
    let mut bytes = vec![0; 68];
    bytes[4..8].copy_from_slice(&device.to_le_bytes());
    bytes[8..16].copy_from_slice(&0x1_2345_6789u64.to_le_bytes());
    bytes[20] = u8::from(channel < 15);
    bytes[22..24].copy_from_slice(&channel.to_le_bytes());
    // Antennas A and B, in dB under a milliwatt.
    bytes[28] = 47;
    bytes[29] = 60;
    bytes
}

impl Board {
    fn register(&self, register: u32) -> u32 {
        self.registers.get(&register).copied().unwrap_or(0)
    }

    fn awake(&self) -> bool {
        self.register(0x24) & 12 == 12
    }

    fn read32(&mut self, register: u32) -> u32 {
        self.reads += 1;
        let value = self.register(register);
        match register {
            // A 7265's own revision, step D.
            0x28 => 0x210,
            0x24 => {
                let ready = u32::from(value & 4 != 0);
                value & !1 | ready | if self.radio_off { 0 } else { 0x0800_0000 }
            }
            0x450 => {
                assert!(self.awake(), "a peripheral read of a sleeping card");
                let address = self.register(0x448) & 0xf_ffff;
                match address {
                    0x2c00 => SCD_BASE,
                    address => self.prph.get(&address).copied().unwrap_or(0),
                }
            }
            0x41c => {
                assert!(self.awake(), "a memory read of a sleeping card");
                let address = self.register(0x40c);
                self.registers.insert(0x40c, address + 4);
                self.sram.get(&address).copied().unwrap_or(0)
            }
            0x1eb0 if !self.stubborn => {
                let busy = |channel: &u32| self.register(0x1d00 + 0x20 * channel) != 0;
                (0..8)
                    .filter(|channel| !busy(channel))
                    .fold(0, |all, channel| all | 0x1_0000 << channel)
            }
            0x1c44 if !self.stubborn => u32::from(self.register(0x1c00) == 0) << 24,
            _ => value,
        }
    }

    fn write32(&mut self, register: u32, value: u32) {
        match register {
            0x08 | 0x10 => {
                let left = self.register(register) & !value;
                self.registers.insert(register, left);
                return;
            }
            0x20 => {
                self.reset(value);
                return;
            }
            0x44c => {
                assert!(self.awake(), "a peripheral write to a sleeping card");
                let address = self.register(0x444) & 0xf_ffff;
                self.prph.insert(address, value);
            }
            0x418 => {
                assert!(self.awake(), "a memory write to a sleeping card");
                let address = self.register(0x410);
                self.registers.insert(0x410, address + 4);
                self.sram.insert(address, value);
            }
            _ => {}
        }
        self.registers.insert(register, value);
        match register {
            0x1e20 if value == 0x8010_0000 => self.copy(),
            0x460 => self.doorbell((value >> 8) as u8, value as u8),
            _ => {}
        }
    }

    fn reset(&mut self, value: u32) {
        if value & 0x80 != 0 {
            self.resets += 1;
            self.running = Running::Nothing;
            self.prph.clear();
            self.sram.clear();
            for register in (0x1900..0x2000).step_by(4).chain([0x08, 0x10, 0x20]) {
                self.registers.remove(&register);
            }
            return;
        }
        if value & 0x200 != 0 {
            self.stops += 1;
            let stopped = if self.stubborn { 0 } else { 0x100 };
            self.registers.insert(0x20, value | stopped);
            return;
        }
        self.registers.insert(0x20, value);
        if value == 0 {
            self.boot();
        }
    }

    /// The service channel's copy into SRAM.
    fn copy(&mut self) {
        assert!(self.awake());
        let target = self.register(0x19c8);
        let tail = self.register(0x194c);
        let source = u64::from(self.register(0x1948)) | u64::from(tail >> 28) << 32;
        let bytes = (tail & 0x0fff_ffff) as usize;
        assert!(bytes > 0 && bytes <= 0x2_0000 && bytes.is_multiple_of(4));
        assert_eq!(self.register(0x1e28), 0x10_1003);
        // The extended address space is open for what lies there alone.
        let extended = self.prph.get(&0x1ff8).copied().unwrap_or(0) & 1 != 0;
        assert_eq!(extended, (0x4_0000..=0x5_7fff).contains(&target));
        for (at, piece) in self
            .bus
            .read(source, bytes)
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
        {
            self.sram
                .insert(target + 4 * at as u32, u32::from_le_bytes(*piece));
        }
        *self.registers.entry(0x08).or_default() |= 1 << 27;
        *self.registers.entry(0x10).or_default() |= 1;
    }

    fn boot(&mut self) {
        let holds = |sections: &Vec<(u32, Vec<u8>)>| {
            sections.iter().all(|(target, bytes)| {
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .enumerate()
                    .all(|(at, piece)| {
                        self.sram.get(&(target + 4 * at as u32))
                            == Some(&u32::from_le_bytes(*piece))
                    })
            })
        };
        let Some((image, _)) = self.images.iter().find(|(_, sections)| holds(sections)) else {
            return;
        };
        self.running = *image;
        self.receive = 0;
        self.at = [0; 32];
        assert_eq!(self.register(0x1c00), 0x8080_1114);
        // `iwl_alive_ntf_v3`.
        let mut alive = vec![0; 72];
        alive[..2].copy_from_slice(&0xcafe_u16.to_le_bytes());
        alive[20..24].copy_from_slice(&ERROR_TABLE.to_le_bytes());
        alive[40..44].copy_from_slice(&SCD_BASE.to_le_bytes());
        self.deliver(1, 0, 0x8000, &alive);
    }

    /// Write one packet into the next receive buffer.
    fn deliver(&mut self, command: u8, group: u8, sequence: u16, data: &[u8]) {
        assert_ne!(self.running, Running::Nothing);
        assert_ne!(
            self.receive,
            self.register(0x1bc8),
            "the host left no receive buffer"
        );
        let ring = u64::from(self.register(0x1bc4)) << 8;
        let entry = self.bus.read(ring + u64::from(4 * self.receive), 4);
        let buffer = u64::from(word(&entry, 0).unwrap()) << 8;
        let mut packet = ((data.len() + 4) as u32 | 0x1_0000).to_le_bytes().to_vec();
        packet.extend([command, group]);
        packet.extend(sequence.to_le_bytes());
        packet.extend(data);
        packet.resize(packet.len().next_multiple_of(0x40), 0xa5);
        packet.extend(0x5555_0000u32.to_le_bytes());
        self.bus.write(buffer, &packet);
        self.receive = (self.receive + 1) % 256;
        let status = u64::from(self.register(0x1bc0)) << 4;
        self.bus.write(status, &(self.receive as u16).to_le_bytes());
    }

    fn notify(&mut self, command: u8, data: &[u8]) {
        self.deliver(command, 0, 0x8000, data);
    }

    fn ring(&self, queue: u8) -> u64 {
        let queue = u32::from(queue);
        let register = match queue {
            0..=15 => 0x19d0 + 4 * queue,
            16..=19 => 0x1bf0 + 4 * (queue - 16),
            _ => 0x1b20 + 4 * (queue - 20),
        };
        u64::from(self.register(register)) << 8
    }

    /// A queue's write index moved: take what it adds, or start it there.
    fn doorbell(&mut self, queue: u8, index: u8) {
        let known = queue == 0 || self.open(queue);
        if self.running == Running::Nothing || !known {
            self.at[usize::from(queue)] = index;
            return;
        }
        while self.at[usize::from(queue)] != index {
            let at = self.at[usize::from(queue)];
            assert_eq!(
                self.register(0x1d00) & 0x8000_0008,
                0x8000_0008,
                "a doorbell before the transmit channels run"
            );
            let tfd = self.bus.read(self.ring(queue) + 128 * u64::from(at), 128);
            let pieces: Vec<Vec<u8>> = (0..usize::from(tfd[3]))
                .map(|piece| {
                    let entry = &tfd[4 + 6 * piece..][..6];
                    let tail = half(entry, 4).unwrap();
                    let address = u64::from(word(entry, 0).unwrap()) | u64::from(tail & 0xf) << 32;
                    self.bus.read(address, usize::from(tail >> 4))
                })
                .collect();
            self.at[usize::from(queue)] = at.wrapping_add(1);
            if queue == 0 {
                assert_eq!(pieces[0].len().min(20), pieces[0].len());
                self.command(at, &pieces.concat());
            } else {
                self.frame(queue, at, &pieces);
            }
            if self.running == Running::Nothing {
                return;
            }
        }
    }

    /// Whether the firmware last configured `queue` to run.
    fn open(&self, queue: u8) -> bool {
        self.commands
            .iter()
            .rev()
            .find(|(_, _, command, data)| *command == 0x1d && data[3] == queue)
            .is_some_and(|(image, _, _, data)| *image == Running::Runtime && data[4] == 1)
    }

    fn command(&mut self, index: u8, bytes: &[u8]) {
        let (command, group) = (bytes[0], bytes[1]);
        assert_eq!(bytes[2..4], [index, 0]);
        let data = if group == 0 {
            bytes[4..].to_vec()
        } else {
            assert_eq!(usize::from(half(bytes, 4).unwrap()), bytes.len() - 8);
            bytes[8..].to_vec()
        };
        if self.crash == Some(command) {
            self.sram.insert(ERROR_TABLE, 1);
            self.sram.insert(ERROR_TABLE + 4, 0x34);
            *self.registers.entry(0x08).or_default() |= 1 << 25;
            return;
        }
        // `sizeof` of each command in the version this firmware declares.
        let size = match (group, command) {
            (0, 0x08) => 36,
            (0, 0x17) => 64,
            (0, 0x18) => 44,
            (0, 0x19 | 0x5c | 0x77 | 0x98) | (5, 0) => 4,
            (0, 0x1d | 0x6a) => 12,
            (0, 0x5d) => 24,
            (0, 0x1e | 0x88 | 0x9b) => 8,
            (0, 0x28) => 60 + 40 + 52 - 4,
            (0, 0x29) => 36,
            (0, 0x2b) => 24,
            (0, 0x2c) => 48,
            (0, 0x4e) => 88,
            (0, 0x51) => 80 + 680 + 12 + 8 + 8 + 480 + 16 + 512 - 24,
            (0, 0x9f | 0xa9) => 40,
            (0, 0xc8) => 28,
            (0, 0xd0) => 12,
            (0, 0xd1) => 92,
            (0, 0xd2) => 44,
            (0, 0x6c) => data.len(),
            (4, 4) => 20,
            other => panic!("a command {other:x?} the model does not know"),
        };
        assert_eq!(data.len(), size, "command {group:#x}/{command:#x}");
        self.commands
            .push((self.running, group, command, data.clone()));
        let sequence = u16::from(index);
        let mut answer = vec![0; 4];
        match (group, command) {
            (0, 0x17 | 0x18) => answer[0] = 1,
            (0, 0x29) => {
                answer = vec![0; 16];
                answer[0] = self.stay;
                answer[8] = 77;
            }
            (0, 0x88) => answer = self.factory(&data),
            (0, 0xc8) => {
                answer = vec![0; 16];
                answer[4..6].copy_from_slice(b"RF");
                answer[12] = CHANNELS.len() as u8;
                for flags in profile() {
                    answer.extend(flags.to_le_bytes());
                }
            }
            _ => {}
        }
        self.deliver(command, group, sequence, &answer);
        match (group, command) {
            (0, 0x6a) if self.running == Running::Init => {
                for (kind, group) in [(1u16, 0u16), (2, 0), (4, 1), (4, 0), (5, 2), (5, 0)] {
                    let mut notice = kind.to_le_bytes().to_vec();
                    notice.extend(6u16.to_le_bytes());
                    notice.extend(group.to_le_bytes());
                    notice.extend([kind as u8; 4]);
                    self.notify(0x6b, &notice);
                }
                self.notify(4, &[]);
            }
            (0, 0x08) => self.phy = data[17].into(),
            (0, 0x28) => self.associated = word(&data, 100) == Some(1),
            (0, 0x29) if data[4] == 1 => {
                let begins = CLOCK.now_us() + self.delay;
                let length = u64::from(word(&data, 28).unwrap()) * 1024;
                self.stay_at = Some((begins, begins + length));
                self.keep_time();
            }
            (0, 0x29) => {
                self.stay_at = None;
                self.visit = false;
            }
            (0, 0x51) => self.scan(&data),
            _ => {}
        }
    }

    /// What `NVM_ACCESS` reads.
    fn factory(&self, request: &[u8]) -> Vec<u8> {
        let section = match half(request, 2).unwrap() {
            0 => {
                let mut hardware = vec![0; 0x60];
                for (at, byte) in LOCAL.into_iter().enumerate() {
                    hardware[0x2a + (at ^ 1)] = byte;
                }
                hardware
            }
            1 => {
                let mut software = vec![0; 0x100];
                software[..2].copy_from_slice(&0x709u16.to_le_bytes());
                software[4] = 0x2f;
                software
            }
            // More than one chunk holds.
            4 => vec![7; 2048],
            other => panic!("factory section {other}"),
        };
        let offset = usize::from(half(request, 4).unwrap());
        let length = usize::from(half(request, 6).unwrap());
        let mut answer = (offset as u16).to_le_bytes().to_vec();
        let Some(rest) = section.get(offset..).filter(|rest| !rest.is_empty()) else {
            answer.extend([0, 0, 0, 0, 1, 0]);
            return answer;
        };
        let part = &rest[..rest.len().min(length)];
        answer.extend((part.len() as u16).to_le_bytes());
        answer.extend(&request[2..4]);
        answer.extend([0, 0]);
        answer.extend(part);
        answer
    }

    /// Begin the stay that is due and end the one that is over.
    fn keep_time(&mut self) {
        let now = CLOCK.now_us();
        let mut notice = vec![0; 24];
        notice[8] = 77;
        notice[20] = 1;
        if let Some((_, until)) = self.stay_at.filter(|(begins, _)| *begins <= now) {
            self.stay_at = None;
            self.stay_until = until;
            self.visit = true;
            notice[16] = 1;
            self.notify(0x2a, &notice);
        } else if self.visit && now >= self.stay_until {
            self.visit = false;
            notice[16] = 2;
            self.notify(0x2a, &notice);
        }
    }

    /// The AP's frames for one of the station's, of an SAE exchange.
    fn exchange(&mut self, frame: &[u8]) {
        let status = half(frame, 28).unwrap();
        let send = |frame: &sae::Frame| {
            let mut body = vec![3, 0];
            body.extend(frame.transaction.to_le_bytes());
            body.extend(frame.status.to_le_bytes());
            body.extend(&frame.data);
            management(0xb0, &body)
        };
        let due = CLOCK.now_us() + self.thinks;
        if half(frame, 26) == Some(1) {
            let mut next = 0x30u8;
            let mut random = || {
                next += 1;
                [next; 32]
            };
            let template = sae::Template::derive(SSID, PASSPHRASE, None);
            let (derivation, template) = if self.h2e {
                (Derivation::HashToElement, Some(&template))
            } else {
                (Derivation::HuntingAndPecking, None)
            };
            let mut ap = Exchange::new(
                derivation,
                PASSPHRASE,
                template,
                None,
                Mac(AP),
                Mac(LOCAL),
                &mut random,
            )
            .unwrap();
            let confirm = ap.receive(1, status, &frame[30..]).unwrap().unwrap();
            self.answer = Some((due, send(&ap.commit())));
            self.exchange = Some((ap, confirm));
        } else {
            let (ap, confirm) = self.exchange.as_mut().unwrap();
            assert_eq!(ap.receive(2, status, &frame[30..]), Ok(None));
            self.answer = Some((due, send(confirm)));
        }
    }

    fn scan(&mut self, request: &[u8]) {
        let channels = usize::from(request[4]);
        let list = request.len() - 512 - 16 - 480;
        let asked: Vec<u16> = (0..channels)
            .map(|at| half(request, list + 12 * at + 4).unwrap())
            .collect();
        if let Some(channel) = self.deaf.filter(|channel| asked.contains(channel)) {
            let mut other = beacon(channel as u8, &RSN);
            other[10] ^= 4;
            other[16] ^= 4;
            let own = core::mem::replace(&mut self.channel, channel);
            self.hear(&other, false);
            self.channel = own;
        }
        if asked.contains(&self.channel) && !self.quiet {
            let beacon = self.beacon();
            self.hear(&beacon, false);
        }
        self.notify(0x6d, &[0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    /// A frame reaches the station's antenna.
    fn hear(&mut self, frame: &[u8], decrypted: bool) {
        // It wraps every 71 minutes.
        self.device_time = self.device_time.wrapping_add(102_400);
        let mut phy = arrival(self.channel, self.device_time);
        phy[28..30].copy_from_slice(&[self.signal, self.signal + 13]);
        self.notify(0xc0, &phy);
        let mut packet = (frame.len() as u16).to_le_bytes().to_vec();
        packet.extend([0, 0]);
        packet.extend(frame);
        // CRC and overrun fine, and CCMP's MIC.
        let status: u32 = 3 | if decrypted { (2 << 8) | (1 << 6) } else { 0 };
        packet.extend(status.to_le_bytes());
        self.notify(0xc1, &packet);
    }

    fn frame(&mut self, queue: u8, at: u8, pieces: &[Vec<u8>]) {
        assert!(self.associated || self.visit, "a frame off its channel");
        assert_eq!(pieces[0].len(), 20);
        let mut command = pieces[..2].concat();
        assert_eq!(command[..4], [0x1c, 0, at, queue]);
        let header = command.split_off(60);
        let data = header[0] & 0x0c == 8;
        let length = 24 + if data && header[0] & 0x80 != 0 { 2 } else { 0 };
        let mut frame = header[..length].to_vec();
        frame.extend(&pieces.get(2).cloned().unwrap_or_default());
        assert_eq!(usize::from(half(&command, 4).unwrap()), frame.len());
        // The scratch the card writes back lies in the first piece.
        let tfd = self.bus.read(self.ring(queue) + 128 * u64::from(at), 128);
        assert_eq!(word(&command, 48).unwrap(), word(&tfd, 4).unwrap() + 12);
        // The scheduler goes by the byte count alone.
        let counts = u64::from(self.prph[&0x2c08]) << 10;
        let count = self
            .bus
            .read(counts + 640 * u64::from(queue) + 2 * u64::from(at), 2);
        let sealed = command[21] == 2;
        let words = (frame.len() + 8 + if sealed { 8 } else { 0 }).div_ceil(4);
        assert_eq!(usize::from(half(&count, 0).unwrap()), words);
        if queue >= 10 {
            let number = half(&frame, 22).unwrap() >> 4;
            assert_eq!(number as u8, at, "a frame out of its place");
        }
        self.taken.push(Taken {
            queue,
            command,
            frame: frame.clone(),
        });
        let mut answer = vec![0; 44];
        answer[0] = 1;
        answer[3] = if self.away() { 15 } else { self.retries };
        // The rate table's color, as the last `LQ_CMD` had it.
        answer[32] = self.sent(0x4e).last().map_or(0, |table| table[4] >> 1 << 4);
        answer[36] = if self.away() { 0x83 } else { 1 };
        answer[40..44].copy_from_slice(&u32::from(at.wrapping_add(1)).to_le_bytes());
        self.deliver(0x1c, 0, u16::from_le_bytes([at, queue]), &answer);
        if self.away() {
            return;
        }
        if self.forgot && frame[0] & 0x0c == 8 {
            if self.rude {
                self.air.push_back((management(0xc0, &[7, 0]), false));
            }
            return;
        }
        let reply = match frame[0] {
            0xb0 if half(&frame, 24) == Some(3) => return self.exchange(&frame),
            0xb0 => management(0xb0, &[0, 0, 2, 0, 0, 0]),
            0x00 => {
                self.forgot = false;
                let mut body = vec![0x11, 0, 0, 0, 1, 0xc0];
                body.extend(rates(self.channel));
                body.extend(high_throughput(self.channel));
                body.extend(WMM);
                self.air.push_back((management(0x10, &body), false));
                let prompt = core::mem::take(&mut self.prompt);
                self.air
                    .extend(prompt.into_iter().map(|frame| (frame, false)));
                return;
            }
            _ => return,
        };
        self.air.push_back((reply, false));
    }

    /// What the air brings between two looks of the host.
    fn pass(&mut self) {
        if self.running != Running::Runtime {
            return;
        }
        self.keep_time();
        if let Some((_, frame)) = self.answer.take_if(|(due, _)| *due <= CLOCK.now_us()) {
            self.air.push_back((frame, false));
        }
        while let Some((frame, decrypted)) = self.air.pop_front() {
            self.hear(&frame, decrypted);
        }
        if (self.associated || self.visit) && !self.away() {
            let beacon = self.beacon();
            self.hear(&beacon, false);
        }
    }

    /// Whether the AP hears nothing of the card, nor the card of it.
    fn away(&self) -> bool {
        self.quiet || self.phy != self.channel
    }

    fn beacon(&self) -> Vec<u8> {
        let mut frame = beacon(self.channel as u8, if self.sae { &RSN_BOTH } else { &RSN });
        if self.h2e {
            frame.extend(sae::H2E_RSNXE);
        }
        if let Some([first, second]) = self.names {
            frame.extend([7, 6, first, second, 4, 36, 4, 30]);
        }
        if let Some([channel, count]) = self.moves {
            frame.extend([37, 3, 0, channel, count]);
            let center = if channel < 149 { 42 } else { 155 };
            frame.extend([196, 5, 194, 3, 1, center, 0]);
        }
        frame
    }

    fn sent(&self, command: u8) -> Vec<&[u8]> {
        self.commands
            .iter()
            .filter(|(_, group, known, _)| *group == 0 && *known == command)
            .map(|(.., data)| &data[..])
            .collect()
    }
}

/// The profile the firmware runs under: France, as the card would say it.
fn profile() -> [u32; CHANNELS.len()] {
    CHANNELS.map(|channel| match channel {
        12..=14 => 1,
        1..=11 => 1 | 1 << 1 | 1 << 3 | 1 << 8 | 1 << 9,
        36..=48 => 1 | 1 << 3 | 1 << 5 | 1 << 8 | 1 << 9 | 1 << 10,
        52..=140 => 1 | 1 << 4 | 1 << 8 | 1 << 9 | 1 << 10,
        // Only listened to, as the card has it for the world.
        149..=161 => 1 | 1 << 8 | 1 << 9 | 1 << 10,
        _ => 0,
    })
}

/// 1 to 11 and 6 to 54 Mb/s, or 6 to 54.
fn rates(channel: u16) -> Vec<u8> {
    if channel < 15 {
        vec![
            1, 8, 0x82, 0x84, 0x8b, 0x96, 12, 18, 24, 36, 50, 4, 48, 72, 96, 108,
        ]
    } else {
        vec![1, 8, 0x8c, 18, 0x98, 36, 0xb0, 72, 96, 108]
    }
}

/// The AP's HT, and on 5 GHz its VHT on 80 MHz around channel 42.
fn high_throughput(channel: u16) -> Vec<u8> {
    let mut elements = HT.to_vec();
    // SGI on 20 and 40 MHz, and 40 MHz itself.
    elements[2] = 0x6e;
    elements[30] = channel as u8;
    if channel >= 36 {
        elements[31] = 5;
        elements.extend([191, 12, 0x20, 0, 0x80, 3]);
        elements.extend([0xfa, 0xff, 0, 0, 0xfa, 0xff, 0, 0]);
        let center = if channel < 149 { 42 } else { 155 };
        elements.extend([192, 5, 1, center, 0, 0, 0]);
    }
    elements
}

fn beacon(channel: u8, rsn: &[u8]) -> Vec<u8> {
    let mut frame = vec![0; 36];
    frame[0] = 0x80;
    frame[4..10].fill(0xff);
    frame[10..16].copy_from_slice(&AP);
    frame[16..22].copy_from_slice(&AP);
    frame[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
    frame[32..34].copy_from_slice(&100u16.to_le_bytes());
    frame[34] = 0x11;
    frame.extend([0, SSID.len() as u8]);
    frame.extend(SSID);
    frame.extend(rates(channel.into()));
    if channel < 15 {
        frame.extend([3, 1, channel]);
    }
    frame.extend([5, 4, 1, 3, 0, 0]);
    frame.extend(rsn);
    frame.extend(high_throughput(channel.into()));
    frame.extend(WMM);
    frame
}

#[derive(Clone)]
struct Io(Rc<RefCell<Board>>);

impl Csr for Io {
    fn read32(&mut self, register: u32) -> Result<u32, AccessError> {
        Ok(self.0.borrow_mut().read32(register))
    }
    fn write32(&mut self, register: u32, value: u32) -> Result<(), AccessError> {
        self.0.borrow_mut().write32(register, value);
        Ok(())
    }
    fn delay_us(&mut self, microseconds: u32) -> Result<(), AccessError> {
        crate::test_clock::advance(CLOCK, microseconds.into());
        Ok(())
    }
}

// SAFETY: the model's registers, which nothing else reaches.
unsafe impl BootIo for Io {
    fn write8(&mut self, register: u32, value: u8) -> Result<(), AccessError> {
        assert_eq!((register, value), (4, 0x40));
        Ok(())
    }
    fn reset_function(&mut self) -> Result<bool, crate::block::BlockError> {
        Ok(false)
    }
}

/// An image file of two images, each of two sections and another
/// processor's behind the separator.
fn image() -> Vec<u8> {
    let mut bytes = vec![0; 88];
    bytes[4..8].copy_from_slice(&0x0a4c_5749_u32.to_le_bytes());
    bytes[8..13].copy_from_slice(b"model");
    bytes[72..76].copy_from_slice(&29u32.to_le_bytes());
    let mut tlv = |kind: u32, data: &[u8]| {
        bytes.extend(kind.to_le_bytes());
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(data);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
    };
    // IWL_UCODE_TLV_API_NEW_VERSION and WIFI_MCC_UPDATE.
    let mut api = vec![0; 8];
    api[4..].copy_from_slice(&((1u32 << 20) | (1 << 9)).to_le_bytes());
    tlv(29, &api);
    tlv(23, &0x0033_0018_u32.to_le_bytes());
    for (image, fill) in [(19, 0x11), (20, 0x22)] {
        for (target, length) in [(0x80_0000_u32, 0x2_0400), (0x4_0000, 0x800)] {
            let mut section = target.to_le_bytes().to_vec();
            section.extend(vec![fill; length]);
            tlv(image, &section);
        }
        for target in [0xffff_cccc_u32, 0x40_0000] {
            let mut section = target.to_le_bytes().to_vec();
            section.extend([0xee; 32]);
            tlv(image, &section);
        }
    }
    for (image, flow, event) in [(0u32, 0x008c_15fbu32, 0x9133u32), (1, 0x008c_15fb, 0)] {
        let mut triggers = image.to_le_bytes().to_vec();
        triggers.extend(flow.to_le_bytes());
        triggers.extend(event.to_le_bytes());
        tlv(22, &triggers);
    }
    bytes
}

type Station = Wifi<Radio<Io>>;

fn board(channel: u16) -> Rc<RefCell<Board>> {
    core::mem::forget(crate::test_clock::virtualize());
    let sections = |fill: u8| {
        vec![
            (0x80_0000, vec![fill; 0x2_0400]),
            (0x4_0000, vec![fill; 0x800]),
        ]
    };
    Rc::new(RefCell::new(Board {
        bus: Arc::new(Bus::default()),
        registers: BTreeMap::new(),
        prph: BTreeMap::new(),
        sram: BTreeMap::new(),
        images: [
            (Running::Runtime, sections(0x11)),
            (Running::Init, sections(0x22)),
        ],
        running: Running::Nothing,
        receive: 0,
        at: [0; 32],
        commands: Vec::new(),
        taken: Vec::new(),
        air: VecDeque::new(),
        channel,
        phy: 0,
        associated: false,
        visit: false,
        stay_at: None,
        stay_until: 0,
        delay: 0,
        sae: false,
        h2e: false,
        forgot: false,
        rude: false,
        thinks: 0,
        names: None,
        moves: None,
        prompt: Vec::new(),
        answer: None,
        deaf: None,
        exchange: None,
        stay: 0,
        reads: 0,
        retries: 0,
        signal: 47,
        quiet: false,
        radio_off: false,
        crash: None,
        stubborn: false,
        resets: 0,
        stops: 0,
        device_time: 0,
    }))
}

fn raise(board: &Rc<RefCell<Board>>) -> Result<Radio<Io>, alloc::string::String> {
    let bytes = image();
    let firmware = Firmware::parse(&bytes).unwrap();
    let domain: Arc<dyn DmaDomain> = board.borrow().bus.clone();
    Radio::bring_up(
        Io(board.clone()),
        &Source::default(),
        &domain,
        CLOCK,
        &firmware,
    )
    .map(|(radio, found)| {
        assert_eq!(found.factory.address, Mac(LOCAL));
        assert_eq!(found.factory.version, 0x709);
        assert_eq!(found.country, *b"FR");
        assert_eq!(found.calibrations, 6);
        assert_eq!(found.firmware, "model");
        radio
    })
}

fn station(board: &Rc<RefCell<Board>>) -> Station {
    station_with(board, Secret::Psk(Zeroizing::new([0; 32])))
}

fn station_with(board: &Rc<RefCell<Board>>, secret: Secret) -> Station {
    station_under(board, secret, &RULES)
}

/// [`station_with`], in a country of `rules`.
fn station_under(
    board: &Rc<RefCell<Board>>,
    secret: Secret,
    rules: &[(u32, u32, u8, u16)],
) -> Station {
    station_of(raise(board).unwrap(), secret, rules)
}

fn station_of(radio: Radio<Io>, secret: Secret, rules: &[(u32, u32, u8, u16)]) -> Station {
    let country = regdb(&[(*b"FR", rules)]).select(*b"FR").unwrap();
    let network = Network {
        alternates: Default::default(),
        ssid: SSID.to_vec(),
        secret,
        country: Some(*b"FR"),
    };
    Rtl8822c::new(radio, Mac(LOCAL), country, CLOCK)
        .unwrap()
        .keep(network, Arc::new(FixedEntropy::default()))
}

fn run(
    wifi: &mut Station,
    board: &Rc<RefCell<Board>>,
    mut done: impl FnMut(&mut Station, &Board) -> bool,
) -> bool {
    for _ in 0..2000 {
        wifi.carrier();
        board.borrow_mut().pass();
        if done(wifi, &board.borrow()) {
            return true;
        }
        crate::test_clock::advance(CLOCK, 5_000);
    }
    false
}

/// Join the model's AP on `channel` through its handshake to an open port.
fn connected(channel: u16) -> (Station, Rc<RefCell<Board>>) {
    let board = board(channel);
    let mut wifi = station(&board);
    join(&mut wifi, &board);
    (wifi, board)
}

/// The join of [`connected`].
fn join(wifi: &mut Station, board: &Rc<RefCell<Board>>) {
    assert!(run(wifi, board, |wifi, _| {
        wifi.radio().station().phase() == Phase::Associated
    }));
    let security = Security::select(&RSN, true).unwrap();
    let ap = Authenticator::between(
        security.suites(),
        Zeroizing::new([0; 32]),
        Mac(AP),
        Mac(LOCAL),
        security.element(),
    );
    shake(wifi, board, ap, &RSN, &[]);
}

/// The AP's 4-way handshake, to an open port.
fn shake(
    wifi: &mut Station,
    board: &Rc<RefCell<Board>>,
    mut ap: Authenticator,
    rsn: &[u8],
    extra: &[u8],
) -> Authenticator {
    let first = data(LOCAL, 0, [0x88, 0x8e], &ap.message_1(), None);
    board.borrow_mut().air.push_back((first, false));
    assert!(run(wifi, board, |_, board| !answers(board).is_empty()));
    ap.message_2(&answers(&board.borrow())[0]);
    let third = data(LOCAL, 1, [0x88, 0x8e], &ap.message_3_with(rsn, extra), None);
    board.borrow_mut().air.push_back((third, false));
    assert!(run(wifi, board, |_, board| answers(board).len() > 1));
    assert!(wifi.carrier());
    ap
}

/// The EAPOL frames the station sent.
fn answers(board: &Board) -> Vec<Vec<u8>> {
    let sent = board.taken.iter();
    sent.filter_map(|taken| eapol(&taken.frame).map(<[u8]>::to_vec))
        .collect()
}

#[test]
fn both_images_come_up_in_turn_and_calibration_carries_over() {
    let board = board(1);
    let radio = raise(&board).unwrap();
    let held = board.borrow();
    let order: Vec<_> = held
        .commands
        .iter()
        .map(|(image, group, command, _)| (*image, *group, *command))
        .collect();
    let init = |command| (Running::Init, 0, command);
    let runtime = |command| (Running::Runtime, 0, command);
    let mut wanted = vec![
        init(0x9b),
        init(0x88),
        init(0x88),
        init(0x88),
        init(0x88),
        init(0x98),
        init(0x6a),
        runtime(0xd1),
        runtime(0x98),
    ];
    wanted.extend([runtime(0x6c); 6]);
    wanted.extend([
        runtime(0x6a),
        runtime(0x9b),
        (Running::Runtime, 5, 0),
        runtime(0x1d),
        runtime(0x18),
        (Running::Runtime, 4, 4),
        runtime(0x77),
        runtime(0xc8),
        runtime(0x28),
        runtime(0xa9),
        runtime(0xd2),
    ]);
    assert_eq!(order, wanted);
    // Configuration, any channel, then each group in order.
    let parts: Vec<_> = held
        .sent(0x6c)
        .iter()
        .map(|part| (part[0], part[2], part[4]))
        .collect();
    assert_eq!(
        parts,
        [
            (1, 6, 0),
            (2, 6, 0),
            (4, 6, 0),
            (4, 6, 1),
            (5, 6, 0),
            (5, 6, 2)
        ]
    );
    let triggers: Vec<_> = held.sent(0x6a).iter().map(|c| word(c, 8)).collect();
    assert_eq!(triggers, [Some(0), Some(0x9133)]);
    // CSR_HW_IF_CONFIG's radio step and dash, of PHY_SKU 0x18.
    assert_eq!(held.register(0) & 0xfe00, (2 << 14) | (1 << 12) | 0x200);
    drop(held);
    assert_eq!(board.borrow().bus.0.lock().unwrap().live.len(), 21);
    drop(radio);
    let held = board.borrow();
    assert_eq!(held.running, Running::Nothing);
    assert_eq!(held.stops, 2);
    assert!(held.bus.0.lock().unwrap().live.is_empty());
}

#[test]
fn a_radio_switched_off_says_so() {
    let board = board(1);
    board.borrow_mut().radio_off = true;
    let error = raise(&board).err().unwrap();
    assert!(error.contains("RF-kill"), "{error}");
    assert!(board.borrow().bus.0.lock().unwrap().live.is_empty());
}

#[test]
fn a_firmware_that_stops_tells_why_and_is_stopped() {
    let board = board(1);
    board.borrow_mut().crash = Some(0xc8);
    let error = raise(&board).err().unwrap();
    assert!(error.contains("runtime setup"), "{error}");
    assert!(error.contains("assert 0x00000034"), "{error}");
    assert_eq!(board.borrow().running, Running::Nothing);
}

#[test]
fn a_card_that_never_confirms_its_stop_keeps_its_memory() {
    let board = board(1);
    let radio = raise(&board).unwrap();
    board.borrow_mut().stubborn = true;
    let before = board.borrow().bus.0.lock().unwrap().live.len();
    drop(radio);
    assert_eq!(board.borrow().bus.0.lock().unwrap().live.len(), before);
}

#[test]
fn a_join_opens_the_port_and_data_flows_both_ways() {
    let (mut wifi, board) = connected(1);
    {
        let held = board.borrow();
        // One scan asks where the country and the card both let it, the other
        // only listens.
        let scans: Vec<Vec<_>> = held
            .sent(0x51)
            .iter()
            .map(|scan| {
                let list = scan.len() - 512 - 16 - 480;
                (0..usize::from(scan[4]))
                    .map(|at| {
                        let entry = &scan[list + 12 * at..];
                        (half(entry, 4).unwrap(), word(entry, 0).unwrap() & 0xfffff)
                    })
                    .collect()
            })
            .collect();
        let asked: Vec<_> = (1..=11)
            .chain([36, 40, 44, 48])
            .map(|number| (number, 0b10))
            .collect();
        assert_eq!(scans[..2], [asked, vec![(12, 0), (13, 0)]]);
        // Authentication and association, at 1 Mb/s, numbered by the card.
        let first = &held.taken[0];
        assert_eq!((first.queue, first.frame[0]), (5, 0xb0));
        assert_eq!(first.rate(), 10 | 1 << 9 | 1 << 14);
        assert_eq!(first.flags(), 1 << 3 | 3 << 11 | 1 << 13);
        // The handshake too leaves at the slowest rate the AP takes.
        let mut answers = held
            .taken
            .iter()
            .filter(|taken| eapol(&taken.frame).is_some());
        assert!(answers.all(|taken| taken.rate() == first.rate()));
        // The interface went from unassociated to associated, timed by the
        // AP's beacon one interval before a DTIM.
        let contexts = held.sent(0x28);
        let last = contexts.last().unwrap();
        assert_eq!(word(last, 100), Some(1));
        let ahead = 100 * 1024;
        assert_eq!(word(last, 108), Some(0x1000 + ahead));
        assert_eq!(word(last, 104), word(last, 140).map(|at| at + ahead));
        assert_eq!((word(last, 116), word(last, 124)), (Some(100), Some(300)));
        assert_eq!(word(last, 136), Some(1));
        // Both keys, the pairwise one of its own entry.
        let keys = held.sent(0x17);
        assert_eq!((keys[0][1], keys[0][2], keys[0][3]), (4, 0x0a, 0));
        assert_eq!((keys[1][1], keys[1][2], keys[1][3]), (1, 0x0a, 0x41));
    }
    wifi.transmit(&ip(0)).unwrap();
    assert!(run(&mut wifi, &board, |_, board| {
        board
            .taken
            .last()
            .is_some_and(|taken| taken.frame[1] & 0x40 != 0)
    }));
    {
        let held = board.borrow();
        let taken = held.taken.last().unwrap();
        let key = held.sent(0x17)[0][4..20].to_vec();
        assert_eq!(taken.queue, 10);
        // CCMP under the pairwise key, at the station's rates.
        assert_eq!(taken.command[21], 2);
        assert_eq!(taken.command[24..40], key);
        assert_eq!(taken.flags() & 0x1010, 0x10);
        // The header and its IV, in halfwords, with its pad told twice.
        assert_eq!(half(&taken.command, 6), Some((17 << 8) | 1 << 13));
        assert_ne!(taken.flags() & 1 << 20, 0);
    }
    let body = [0x45, 0, 0, 20, 9, 9];
    let down = data(LOCAL, 2, [8, 0], &body, Some((0, 1)));
    board.borrow_mut().air.push_back((down, true));
    board.borrow_mut().pass();
    wifi.carrier();
    let ethernet = wifi.receive().unwrap().unwrap();
    assert_eq!(ethernet[14..], body);
    // An encrypted frame the card did not decrypt goes no further.
    let bad = data(LOCAL, 3, [8, 0], &body, Some((0, 2)));
    board.borrow_mut().air.push_back((bad, false));
    board.borrow_mut().pass();
    wifi.carrier();
    assert!(wifi.receive().unwrap().is_none());
}

#[test]
fn a_join_goes_on_whatever_status_its_stay_is_answered_with() {
    let board = board(1);
    board.borrow_mut().stay = 1;
    let mut wifi = station(&board);
    assert!(run(&mut wifi, &board, |wifi, _| {
        wifi.radio().station().phase() == Phase::Associated
    }));
}

#[test]
fn an_ap_that_ends_the_link_is_left_cleanly_and_joined_again() {
    let (mut wifi, board) = connected(1);
    wifi.transmit(&ip(0)).unwrap();
    wifi.carrier();
    let before = board.borrow().commands.len();
    board
        .borrow_mut()
        .air
        .push_back((management(0xc0, &[7, 0]), false));
    assert!(run(&mut wifi, &board, |_, board| {
        board.commands[before..].iter().any(|c| c.2 == 0x19)
    }));
    {
        let held = board.borrow();
        let left: Vec<u8> = held.commands[before..]
            .iter()
            .map(|(.., command, _)| *command)
            .collect();
        let at = |wanted| left.iter().position(|command| *command == wanted).unwrap();
        // Drained, flushed, its queues off, then removed.
        assert!(at(0x18) < at(0x1e) && at(0x1e) < at(0x1d) && at(0x1d) < at(0x19));
    }
    let state = Link::diagnostic(&mut wifi).unwrap();
    assert!(
        state.contains("lost=false") && !state.contains("heard=0"),
        "{state}"
    );
    let joins = |board: &Board| {
        let association = |taken: &&Taken| taken.frame[0] == 0;
        board.taken.iter().filter(association).count()
    };
    let notices: Vec<_> = core::iter::from_fn(|| wifi.take_diagnostic()).collect();
    assert!(
        notices
            .iter()
            .any(|line| line == "iwlmvm: link 1 ended: PeerDeparture(7)"),
        "{notices:?}"
    );
    // It is sought at once, on its channel alone.
    let mut looks = 0;
    assert!(run(&mut wifi, &board, |wifi, board| {
        looks += 1;
        joins(board) == 2 && wifi.radio().station().phase() == Phase::Associated
    }));
    assert!(looks < 200, "{looks} looks of 5 ms");
    assert_eq!(board.borrow().sent(0x51).last().unwrap()[4], 1);
}

fn notices(wifi: &mut Station) -> Vec<alloc::string::String> {
    core::iter::from_fn(|| wifi.take_diagnostic()).collect()
}

#[test]
fn an_ap_gone_quiet_is_sought_on_every_channel_after_its_own() {
    let (mut wifi, board) = connected(1);
    board.borrow_mut().quiet = true;
    let before = board.borrow().sent(0x51).len();
    let began = CLOCK.now_us();
    assert!(run(&mut wifi, &board, |wifi, _| {
        wifi.radio().station().phase() != Phase::Associated
    }));
    let silent = CLOCK.now_us() - began;
    assert!((4_900_000..5_300_000).contains(&silent), "{silent}");
    let told = notices(&mut wifi);
    assert!(
        told.iter()
            .any(|line| line == "iwlmvm: link 1 ended: the AP went quiet"),
        "{told:?}"
    );
    assert!(run(&mut wifi, &board, |_, board| {
        board.sent(0x51)[before..].iter().any(|scan| scan[4] > 1)
    }));
    {
        let held = board.borrow();
        let scans: Vec<_> = held.sent(0x51)[before..]
            .iter()
            .map(|scan| scan[4])
            .collect();
        assert_eq!(scans.iter().position(|&channels| channels > 1), Some(12));
        // The stale record of an AP nothing hears is not joined.
        assert!(held.sent(0x18).last().is_some());
        assert_eq!(held.taken.iter().filter(|t| t.frame[0] == 0xb0).count(), 1);
    }
    board.borrow_mut().quiet = false;
    assert!(run(&mut wifi, &board, |wifi, _| {
        wifi.radio().station().phase() == Phase::Associated
    }));
}

#[test]
fn a_link_outlives_an_ap_away_for_three_seconds() {
    let (mut wifi, board) = connected(1);
    board.borrow_mut().quiet = true;
    for _ in 0..600 {
        wifi.carrier();
        board.borrow_mut().pass();
        crate::test_clock::advance(CLOCK, 5_000);
    }
    assert!(wifi.carrier());
    board.borrow_mut().quiet = false;
    let mut looks = 0;
    assert!(run(&mut wifi, &board, |_, _| {
        looks += 1;
        looks > 400
    }));
    assert!(wifi.carrier());
    let told = notices(&mut wifi);
    assert!(
        told.iter().any(|line| line.contains("and the link held")),
        "{told:?}"
    );
    let joins = |board: &Board| board.taken.iter().filter(|t| t.frame[0] == 0).count();
    assert_eq!(joins(&board.borrow()), 1);
}

#[test]
fn an_ap_that_sends_no_key_is_asked_again_soon() {
    let board = board(1);
    let mut wifi = station(&board);
    let joins = |board: &Board| board.taken.iter().filter(|t| t.frame[0] == 0).count();
    wifi.join_network(SSID, Secret::Psk(Zeroizing::new([0; 32])));
    assert!(run(&mut wifi, &board, |_, board| joins(board) == 1));
    let began = CLOCK.now_us();
    assert!(run(&mut wifi, &board, |_, board| joins(board) == 3));
    let waited = CLOCK.now_us() - began;
    assert!(waited < 9_500_000, "{waited}");
    assert!(wifi.take_join().is_none());
}

/// A phone's hotspot on channel 149, which no country was named for.
#[test]
fn the_top_of_5_ghz_is_joined_within_the_power_of_the_aps_country() {
    const WORLD: [(u32, u32, u8, u16); 2] = [
        (2_402_000, 2_472_000, 0, 2000),
        (5_735_000, 5_835_000, 0, 2000),
    ];
    const STRICT: [(u32, u32, u8, u16); 1] = [(5_725_000, 5_875_000, 0, 1000)];
    let mut told = Vec::new();
    for names in [None, Some(*b"FR"), Some(*b"ZQ")] {
        let board = board(149);
        board.borrow_mut().names = names;
        let country = regdb(&[(*b"00", &WORLD), (*b"FR", &STRICT)])
            .select(*b"00")
            .unwrap();
        let network = Network {
            alternates: Default::default(),
            ssid: SSID.to_vec(),
            secret: Secret::Psk(Zeroizing::new([0; 32])),
            country: None,
        };
        let radio = raise(&board).unwrap();
        let mut wifi = Rtl8822c::new(radio, Mac(LOCAL), country, CLOCK)
            .unwrap()
            .keep(network, Arc::new(FixedEntropy::default()));
        let joined = run(&mut wifi, &board, |wifi, _| {
            wifi.radio().station().phase() == Phase::Associated
        });
        assert!(joined, "{:?}", notices(&mut wifi));
        let held = board.borrow();
        assert_eq!(held.sent(0x08).last().unwrap()[17], 149);
        told.push(half(held.sent(0x9f).last().unwrap(), 8).unwrap());
    }
    // In eighths of a dBm: 25 mW, the country's 10 dBm, and 25 mW again.
    assert_eq!(told, [112, 80, 112]);
}

#[test]
fn a_join_tries_5_ghz_first_and_falls_back_to_the_other_band() {
    let board = board(1);
    board.borrow_mut().deaf = Some(36);
    let mut wifi = station(&board);
    wifi.join_network(SSID, Secret::Psk(Zeroizing::new([0; 32])));
    let began = CLOCK.now_us();
    assert!(run(&mut wifi, &board, |wifi, _| {
        wifi.radio().station().phase() == Phase::Associated
    }));
    let took = CLOCK.now_us() - began;
    assert!(took < 5_000_000, "{took}");
    assert!(wifi.take_join().is_none());
    let held = board.borrow();
    let channels: Vec<u8> = held.sent(0x08).iter().map(|phy| phy[17]).collect();
    assert!(channels.starts_with(&[36, 1]), "{channels:?}");
}

/// Join the model's AP by WPA3, to association, and its side of the handshake.
fn proved(board: &Rc<RefCell<Board>>) -> (Station, Authenticator) {
    proved_under(board, &RULES)
}

/// [`proved`], in a country of `rules`.
fn proved_under(
    board: &Rc<RefCell<Board>>,
    rules: &[(u32, u32, u8, u16)],
) -> (Station, Authenticator) {
    board.borrow_mut().sae = true;
    let mut wifi = station_under(board, Secret::parse(PASSPHRASE).unwrap(), rules);
    // As the guest's menu asks.
    assert!(wifi.join_network(SSID, Secret::parse(PASSPHRASE).unwrap()));
    let joined = run(&mut wifi, board, |wifi, _| {
        wifi.radio().station().phase() == Phase::Associated
    });
    assert!(joined, "{:?}", notices(&mut wifi));
    let pmk = board.borrow().exchange.as_ref().unwrap().0.pmk().unwrap();
    let security = Security::select(&RSN_BOTH, true).unwrap();
    let mut own = security.element();
    if board.borrow().h2e {
        own.extend(sae::H2E_RSNXE);
    }
    let ap = Authenticator::between(security.suites(), pmk, Mac(AP), Mac(LOCAL), own);
    (wifi, ap)
}

/// The association requests the AP had.
fn requests(board: &Board) -> Vec<&[u8]> {
    let association = |taken: &&Taken| taken.frame[0] == 0;
    let frames = board.taken.iter().filter(association);
    frames.map(|taken| &taken.frame[..]).collect()
}

/// An iPhone's hotspot: its authenticator drops a second message that does
/// not repeat the RSNXE of the association request.
#[test]
fn an_iphones_wpa3_hotspot_is_joined_at_the_first_try() {
    for channel in [36, 6] {
        let board = board(channel);
        board.borrow_mut().h2e = true;
        let (mut wifi, ap) = proved(&board);
        let has = |frame: &[u8]| frame.windows(3).any(|part| part == sae::H2E_RSNXE);
        assert!(has(requests(&board.borrow())[0]));
        // `message_2` compares the elements whole.
        shake(&mut wifi, &board, ap, &RSN_BOTH, &IGTK_KDE);
        assert_eq!(requests(&board.borrow()).len(), 1);
        let told = notices(&mut wifi);
        assert!(!told.iter().any(|line| line.contains("timed out")));
    }
}

/// "Maximize Compatibility" moves an iPhone's hotspot to 2.4 GHz and back
/// without a word.
#[test]
fn a_hotspot_that_changes_band_is_followed_by_itself() {
    for (from, to) in [(36, 6), (6, 36)] {
        let (mut wifi, board) = connected(from);
        board.borrow_mut().channel = to;
        let began = CLOCK.now_us();
        let mut look = || run(&mut wifi, &board, |_, board| requests(board).len() == 2);
        let followed = look() || look();
        let took = CLOCK.now_us() - began;
        assert!(followed && took < 15_000_000, "{from} {to} {took}");
        let held = board.borrow();
        let last = held.sent(0x08).last().map(|phy| phy[17]);
        assert_eq!(last, Some(to as u8));
    }
}

/// A phone moves its hotspot to a clearer channel with the station on it.
#[test]
fn a_hotspot_that_changes_channel_keeps_its_link() {
    // The card only listens on the top of the band until an AP is heard there.
    let rules = [
        (2_402_000, 2_482_000, 0, 2000),
        (5_170_000, 5_250_000, 0, 2000),
        (5_735_000, 5_835_000, 0, 1400),
    ];
    for (from, to) in [(44u16, 149u16), (149, 44), (1, 11)] {
        let board = board(from);
        let (mut wifi, ap) = proved_under(&board, &rules);
        shake(&mut wifi, &board, ap, &RSN_BOTH, &IGTK_KDE);
        board.borrow_mut().moves = Some([to as u8, 3]);
        assert!(run(&mut wifi, &board, |_, board| board.phy == to));
        {
            let mut held = board.borrow_mut();
            held.moves = None;
            held.channel = to;
            let moved = held.sent(0x08).last().map(|phy| phy[16..20].to_vec());
            // All of the 80 MHz the new channel is in, 10 MHz over its middle
            // or 30 under it (`iwl_mvm_get_ctrl_pos`), or 2.4 GHz's 20.
            let expected = match to {
                44 => vec![0, 44, 2, 4],
                149 => vec![0, 149, 2, 1],
                _ => vec![1, 11, 0, 0],
            };
            assert_eq!(moved, Some(expected));
            // Bluetooth is told of the 2.4 GHz channel to keep clear of.
            let clear = (to == 11).then(|| {
                let control = Channel {
                    band: Band::Ghz2,
                    number: 11,
                    frequency_mhz: 2462,
                };
                wire::bluetooth_channel(Some(&ChannelDefinition {
                    control,
                    width: Width::Mhz20,
                    center1_mhz: 2462,
                    center2_mhz: None,
                    punctured: 0,
                }))
            });
            let told = held.sent(0x5d).last().map(|told| told.to_vec());
            assert_eq!(told, clear);
        }
        for number in 1..=50u8 {
            wifi.transmit(&ip(number)).unwrap();
            let value = [0x45, 0, 0, 20, 9, number];
            let down = data(LOCAL, number.into(), [8, 0], &value, Some((0, number)));
            board.borrow_mut().air.push_back((down, true));
            board.borrow_mut().pass();
            wifi.carrier();
            let came = wifi.receive().unwrap().map(|frame| frame[14..].to_vec());
            assert_eq!(came, Some(value.to_vec()), "{from} {to} {number}");
            crate::test_clock::advance(CLOCK, 5_000);
        }
        // Long enough for a dead link to be told and left.
        let mut looks = 0;
        assert!(run(&mut wifi, &board, |_, _| {
            looks += 1;
            looks > 1000
        }));
        assert!(wifi.carrier());
        assert_eq!(requests(&board.borrow()).len(), 1);
        assert_eq!(wifi.association().map(|bss| bss.channel), Some(to));
        // A link lost later is sought first where it was, not where it began.
        let scans = board.borrow().sent(0x51).len();
        board.borrow_mut().quiet = true;
        assert!(run(&mut wifi, &board, |_, board| {
            board.sent(0x51).len() > scans
        }));
        let held = board.borrow();
        let scan = held.sent(0x51)[scans];
        let list = scan.len() - 512 - 16 - 480;
        assert_eq!((scan[4], half(scan, list + 4)), (1, Some(to)));
    }
}

/// An AP's first key message comes with its answer, in one look of the host.
#[test]
fn a_first_key_on_the_heels_of_the_answer_is_answered_at_once() {
    let board = board(36);
    let mut wifi = station(&board);
    let security = Security::select(&RSN, true).unwrap();
    let mut ap = Authenticator::between(
        security.suites(),
        Zeroizing::new([0; 32]),
        Mac(AP),
        Mac(LOCAL),
        security.element(),
    );
    // Another station's broadcast comes between them.
    let other = data([0xff; 6], 1, [8, 6], &[0; 28], Some((1, 9)));
    let first = data(LOCAL, 0, [0x88, 0x8e], &ap.message_1(), None);
    board.borrow_mut().prompt = vec![other, first];
    assert!(run(&mut wifi, &board, |_, board| requests(board).len() == 1));
    let asked = CLOCK.now_us();
    assert!(run(&mut wifi, &board, |_, board| !answers(board).is_empty()));
    assert!(CLOCK.now_us() - asked < 500_000);
    ap.message_2(&answers(&board.borrow())[0]);
    let third = data(LOCAL, 1, [0x88, 0x8e], &ap.message_3(&RSN), None);
    board.borrow_mut().air.push_back((third, false));
    assert!(run(&mut wifi, &board, |_, board| board.sent(0x17).len() == 2));
    assert!(wifi.carrier());
    assert_eq!(requests(&board.borrow()).len(), 1);
}

/// The AP renews its group key, then the link's own, with data on the way.
#[test]
fn a_link_goes_on_when_its_keys_are_renewed() {
    let board = board(36);
    let (mut wifi, ap) = proved(&board);
    let mut ap = shake(&mut wifi, &board, ap, &RSN_BOTH, &IGTK_KDE);
    let mut sequence = 1;
    let mut exchange = |wifi: &mut Station, receiver: [u8; 6], key: (u8, u8)| {
        sequence += 1;
        let value = [0x45, 0, 0, 20, key.0, key.1];
        wifi.transmit(&ip(key.1)).unwrap();
        let down = data(receiver, sequence, [8, 0], &value, Some(key));
        board.borrow_mut().air.push_back((down, true));
        board.borrow_mut().pass();
        wifi.carrier();
        let came = wifi.receive().unwrap().map(|frame| frame[14..].to_vec());
        assert_eq!(came, Some(value.to_vec()), "{key:?}");
    };
    // The AP says its group has had seven frames.
    const EVERYONE: [u8; 6] = [0xff; 6];
    exchange(&mut wifi, LOCAL, (0, 1));
    exchange(&mut wifi, EVERYONE, (1, 8));
    // The group's, asked and answered under the link's own key: the other
    // index each time, so that the third takes the first's place.
    for (round, index) in [2, 1, 2].into_iter().enumerate() {
        let (round, own) = (round as u8, 2 + 3 * round as u8);
        let group = ap.group_message_with(index, &[0x60 + round; 16]);
        let first = data(
            LOCAL,
            100 + u16::from(own),
            [0x88, 0x8e],
            &group,
            Some((0, own)),
        );
        board.borrow_mut().air.push_back((first, true));
        let told = answers(&board.borrow()).len();
        assert!(run(&mut wifi, &board, |_, board| answers(board).len() > told));
        ap.signed_reply(&answers(&board.borrow())[told], 0x300);
        exchange(&mut wifi, LOCAL, (0, own + 1));
        exchange(&mut wifi, EVERYONE, (index, 8));
        exchange(&mut wifi, LOCAL, (0, own + 2));
    }
    // The link's: its packet numbers start over with it.
    let told = answers(&board.borrow()).len();
    let first = data(LOCAL, 120, [0x88, 0x8e], &ap.message_1(), Some((0, 20)));
    board.borrow_mut().air.push_back((first, true));
    assert!(run(&mut wifi, &board, |_, board| answers(board).len() > told));
    ap.message_2(&answers(&board.borrow())[told]);
    let third = ap.message_3_with(&RSN_BOTH, &IGTK_KDE);
    let third = data(LOCAL, 121, [0x88, 0x8e], &third, Some((0, 21)));
    board.borrow_mut().air.push_back((third, true));
    assert!(run(&mut wifi, &board, |_, board| answers(board).len()
        > told + 1));
    let before = board.borrow().taken.len();
    exchange(&mut wifi, LOCAL, (0, 1));
    exchange(&mut wifi, EVERYONE, (1, 8));
    exchange(&mut wifi, LOCAL, (0, 2));
    let mut looks = 0;
    assert!(run(&mut wifi, &board, |_, _| {
        looks += 1;
        looks > 1000
    }));
    assert!(wifi.carrier());
    let held = board.borrow();
    assert_eq!(requests(&held).len(), 1);
    // What the station sent after it, and its own numbers from one again.
    let numbers: Vec<u8> = held.taken[before..]
        .iter()
        .filter(|taken| taken.frame[0] == 0x88)
        .map(|taken| taken.frame[26])
        .collect();
    assert_eq!(numbers[..3], [1, 2, 3]);
}

/// An AP whose handshake after SAE goes nowhere is joined by WPA2 soon.
#[test]
fn a_handshake_that_stalls_after_sae_is_tried_by_psk_next() {
    let board = board(36);
    let (mut wifi, mut ap) = proved(&board);
    let began = CLOCK.now_us();
    let first = data(LOCAL, 0, [0x88, 0x8e], &ap.message_1(), None);
    board.borrow_mut().air.push_back((first, false));
    assert!(run(&mut wifi, &board, |_, board| requests(board).len() == 2));
    let waited = CLOCK.now_us() - began;
    assert!(waited < 6_500_000, "{waited}");
    let held = board.borrow();
    // The AKM the request names: SAE, then PSK.
    let akm = |frame: &[u8]| {
        let at = frame.windows(2).position(|part| part == [48, 20]).unwrap();
        frame[at + 19]
    };
    let asked: Vec<_> = requests(&held).iter().map(|frame| akm(frame)).collect();
    assert_eq!(asked, [8, 2]);
}

/// The SA Query requests the station sent, opened.
fn queries(board: &Board) -> usize {
    let query = |taken: &&Taken| taken.frame[0] == 0xd0 && taken.frame[1] & 0x40 != 0;
    board.taken.iter().filter(query).count()
}

/// An AP that forgot a station under PMF answers its data with a departure
/// it has no key for.
#[test]
fn an_ap_that_forgot_the_station_is_asked_and_left() {
    let board = board(36);
    let (mut wifi, ap) = proved(&board);
    shake(&mut wifi, &board, ap, &RSN_BOTH, &IGTK_KDE);
    {
        let mut held = board.borrow_mut();
        held.forgot = true;
        held.rude = true;
    }
    wifi.transmit(&ip(0)).unwrap();
    let began = CLOCK.now_us();
    assert!(run(&mut wifi, &board, |_, board| requests(board).len() == 2));
    let waited = CLOCK.now_us() - began;
    assert!((1_000_000..3_000_000).contains(&waited), "{waited}");
    // `sa_query_retry_timeout` over `sa_query_max_timeout`.
    assert_eq!(queries(&board.borrow()), 5);
    let told = notices(&mut wifi);
    assert!(
        told.iter()
            .any(|line| line == "iwlmvm: link 1 ended: the AP no longer knows this station"),
        "{told:?}"
    );
}

/// The same, by an AP that says nothing at all.
#[test]
fn a_link_that_carries_nothing_back_is_left() {
    for protected in [true, false] {
        let (mut wifi, board) = if protected {
            let board = board(36);
            let (mut wifi, ap) = proved(&board);
            shake(&mut wifi, &board, ap, &RSN_BOTH, &IGTK_KDE);
            (wifi, board)
        } else {
            connected(1)
        };
        board.borrow_mut().forgot = true;
        let began = CLOCK.now_us();
        for _ in 0..40 {
            if wifi.carrier() {
                wifi.transmit(&ip(0)).unwrap();
            }
            let mut looks = 0;
            run(&mut wifi, &board, |_, board| {
                looks += 1;
                looks > 100 || requests(board).len() == 2
            });
            if requests(&board.borrow()).len() == 2 {
                break;
            }
        }
        let waited = CLOCK.now_us() - began;
        let bounds = if protected {
            5_000_000..8_000_000
        } else {
            12_000_000..14_000_000
        };
        assert!(bounds.contains(&waited), "{protected} {waited}");
    }
}

/// A client without an address asks everyone, and hears nothing.
#[test]
fn a_link_that_never_answered_is_left_too() {
    let (mut wifi, board) = connected(1);
    board.borrow_mut().forgot = true;
    let mut everyone = ip(0);
    everyone[..6].fill(0xff);
    let mut leaves = Vec::new();
    for look in 0..6_000u32 {
        if look.is_multiple_of(100) && wifi.carrier() {
            wifi.transmit(&everyone).unwrap();
        }
        wifi.carrier();
        board.borrow_mut().pass();
        let count = notices(&mut wifi)
            .iter()
            .filter(|line| line.contains("frames went unanswered"))
            .count();
        leaves.extend(core::iter::repeat_n(u64::from(look) * 5_000, count));
        crate::test_clock::advance(CLOCK, 5_000);
        if leaves.len() == 1 && requests(&board.borrow()).len() == 2 {
            break;
        }
    }
    assert_eq!(leaves.len(), 1, "{leaves:?}");
    assert!((12_000_000..13_500_000).contains(&leaves[0]), "{leaves:?}");
}

/// A network that answers now and then keeps its link.
#[test]
fn a_link_is_kept_where_something_comes_back() {
    let (mut wifi, board) = connected(1);
    let mut number = 0;
    for look in 0..12_000u32 {
        if look.is_multiple_of(50) {
            wifi.transmit(&ip(0)).unwrap();
        }
        if look.is_multiple_of(1800) {
            number += 1;
            let body = [0x45, 0, 0, 20, 9, 9];
            let down = data(
                LOCAL,
                1 + u16::from(number),
                [8, 0],
                &body,
                Some((0, number)),
            );
            board.borrow_mut().air.push_back((down, true));
        }
        wifi.carrier();
        while wifi.receive().unwrap().is_some() {}
        board.borrow_mut().pass();
        crate::test_clock::advance(CLOCK, 5_000);
    }
    assert!(wifi.carrier());
    assert_eq!(requests(&board.borrow()).len(), 1);
}

/// The elements of the association request that message 2 must repeat, as an
/// authenticator that holds the station to them reads them.
fn repeated(request: &[u8]) -> Vec<u8> {
    // The header, the capabilities and the listen interval.
    let mut rest = &request[28..];
    let mut held = Vec::new();
    while let [id, length, ..] = *rest {
        let (element, next) = rest.split_at(2 + usize::from(length));
        if matches!(id, 48 | 244) {
            held.extend_from_slice(element);
        }
        rest = next;
    }
    held
}

/// An evening with a phone: it forgets the station, with and without a word,
/// goes out of reach and changes band, and the link always comes back.
#[test]
fn an_iphones_hotspot_is_joined_again_whatever_ended_the_link() {
    let board = board(36);
    {
        let mut held = board.borrow_mut();
        held.sae = true;
        held.h2e = true;
        held.rude = true;
    }
    let mut wifi = station_with(&board, Secret::parse(PASSPHRASE).unwrap());
    assert!(wifi.join_network(SSID, Secret::parse(PASSPHRASE).unwrap()));
    let left = |wifi: &Station| wifi.radio().station().phase() != Phase::Associated;
    let mut slowest = [0; 4];
    let mut ended = (0, CLOCK.now_us());
    for round in 0..80 {
        let mut look = || {
            run(&mut wifi, &board, |wifi, board| {
                wifi.radio().station().phase() == Phase::Associated && requests(board).len() == 1
            })
        };
        let joined = look() || look() || look();
        assert!(joined, "round {round}: {:?}", notices(&mut wifi));
        let own = repeated(requests(&board.borrow())[0]);
        assert!(own.ends_with(&sae::H2E_RSNXE), "round {round}");
        let pmk = board.borrow().exchange.as_ref().unwrap().0.pmk().unwrap();
        let security = Security::select(&RSN_BOTH, true).unwrap();
        let ap = Authenticator::between(security.suites(), pmk, Mac(AP), Mac(LOCAL), own);
        shake(&mut wifi, &board, ap, &RSN_BOTH, &IGTK_KDE);
        let took = &mut slowest[ended.0];
        *took = (*took).max(CLOCK.now_us() - ended.1);
        for _ in 0..5 {
            wifi.transmit(&ip(0)).unwrap();
        }
        run(&mut wifi, &board, |_, _| false);
        assert!(wifi.carrier(), "round {round}: {:?}", notices(&mut wifi));
        let state = Link::diagnostic(&mut wifi).unwrap();
        assert!(
            state.contains("lost=false") && state.contains("waiting=[]"),
            "{state}"
        );
        notices(&mut wifi);

        board.borrow_mut().taken.clear();
        ended = (round % 4, CLOCK.now_us());
        match round % 4 {
            0 => {
                let mut held = board.borrow_mut();
                held.forgot = true;
                held.air.push_back((management(0xc0, &[7, 0]), false));
            }
            1 => {
                board.borrow_mut().quiet = true;
                let gone = run(&mut wifi, &board, |wifi, _| left(wifi));
                assert!(gone, "round {round}");
                board.borrow_mut().quiet = false;
            }
            2 => {
                let mut held = board.borrow_mut();
                held.channel = if held.channel == 36 { 6 } else { 36 };
            }
            _ => {
                {
                    let mut held = board.borrow_mut();
                    held.forgot = true;
                    held.rude = false;
                }
                let mut looks = 0;
                while wifi.carrier() {
                    looks += 1;
                    assert!(looks < 40, "round {round}");
                    wifi.transmit(&ip(0)).unwrap();
                    let mut steps = 0;
                    run(&mut wifi, &board, |wifi, _| {
                        steps += 1;
                        steps > 60 || left(wifi)
                    });
                }
                board.borrow_mut().rude = true;
            }
        }
    }
    // Told, silent, moved, forgotten without a word.
    for (took, most) in slowest.iter().zip([4, 8, 16, 10]) {
        assert!(*took < most * 1_000_000, "{slowest:?}");
    }
    let held = board.borrow();
    let added = held.sent(0x18).iter().filter(|add| add[0] == 0).count();
    assert!(added - held.sent(0x19).len() <= 2, "{added}");
}

/// WPA3 on 5 GHz, on a computer slow enough for the password's element to
/// outlast the stay that the join began with.
#[test]
fn an_sae_exchange_stays_on_the_channel_for_each_of_its_frames() {
    let board = board(36);
    {
        let mut held = board.borrow_mut();
        held.sae = true;
        held.delay = 60_000;
        // Past the 500 ms that a frame nothing is known of waits.
        held.thinks = 900_000;
    }
    let mut wifi = station_with(&board, Secret::parse(PASSPHRASE).unwrap());
    let mut done = false;
    for _ in 0..1500 {
        wifi.carrier();
        board.borrow_mut().pass();
        if wifi.radio().station().phase() == Phase::Associated {
            done = true;
            break;
        }
        crate::test_clock::advance(CLOCK, 20_000);
    }
    let told = notices(&mut wifi);
    assert!(done, "{told:?}");
    assert!(wifi.radio().station().requires_protected_management());
    let pmk = board.borrow().exchange.as_ref().unwrap().0.pmk().unwrap();
    let security = Security::select(&RSN_BOTH, true).unwrap();
    let ap = Authenticator::between(
        security.suites(),
        pmk,
        Mac(AP),
        Mac(LOCAL),
        security.element(),
    );
    shake(&mut wifi, &board, ap, &RSN_BOTH, &IGTK_KDE);
    let held = board.borrow();
    // The AP's management frames come under its keys (STA_KEY_MFP).
    let keys: Vec<_> = held.sent(0x17).iter().map(|key| key[3] & 0x80).collect();
    assert_eq!(keys, [0x80, 0x80]);
    let sent: Vec<_> = held
        .taken
        .iter()
        .filter(|taken| taken.frame[0] == 0xb0)
        .map(|taken| half(&taken.frame, 26).unwrap())
        .collect();
    assert_eq!(sent, [1, 2]);
    let stays: Vec<_> = held
        .sent(0x29)
        .iter()
        .filter(|stay| stay[4] == 1)
        .map(|stay| word(stay, 28).unwrap())
        .collect();
    // The join's, the exchange's, and the association's once that ran short.
    assert_eq!(stays, [600, 2000, 600]);
}

#[test]
fn a_5ghz_join_runs_at_80mhz_on_one_stream() {
    let (_, board) = connected(36);
    let held = board.borrow();
    let phy = held.sent(0x08).last().unwrap().to_vec();
    // 5 GHz, channel 36, 80 MHz, the lowest of its four.
    assert_eq!(phy[16..20], [0, 36, 2, 1]);
    // VHT, 80 MHz, MCS 6 to begin with.
    let table = held.sent(0x4e).last().unwrap().to_vec();
    let first = word(&table, 20).unwrap();
    assert_eq!(first & 0x0400_1900, 0x0400_1000);
    assert_eq!(first & 0x0fff_0010, 0x0400_0000);
    // 23 dBm of the country's rules, in eighths.
    assert_eq!(half(held.sent(0x9f).last().unwrap(), 8), Some(184));
    let station = held.sent(0x18).last().unwrap().to_vec();
    assert_eq!(word(&station, 20).unwrap() >> 26 & 3, 2);
}

#[test]
fn a_connected_card_is_read_in_memory() {
    let (mut wifi, board) = connected(1);
    let before = board.borrow().reads;
    let mut frames = 0;
    // A second of turns, with a frame of the AP's in every tenth.
    for turn in 0..1000u16 {
        if turn % 10 == 0 {
            let number = turn / 10;
            let value = [0x45, 0, 0, 20, 9, number as u8];
            let down = data(LOCAL, number, [8, 0], &value, Some((0, number as u8 + 1)));
            board.borrow_mut().air.push_back((down, true));
        }
        board.borrow_mut().pass();
        while wifi.receive().unwrap().is_some() {
            frames += 1;
        }
        crate::test_clock::advance(CLOCK, 1_000);
    }
    assert_eq!(frames, 100);
    let reads = board.borrow().reads - before;
    assert!((40..=60).contains(&reads), "{reads} register reads");
}

#[test]
fn a_lost_firmware_fails_the_radio_and_nothing_of_it_runs_on() {
    let (mut wifi, board) = connected(1);
    {
        let mut held = board.borrow_mut();
        held.sram.insert(ERROR_TABLE, 1);
        held.sram.insert(ERROR_TABLE + 4, 0x1006);
        *held.registers.entry(0x08).or_default() |= 1 << 25;
    }
    // The card is asked now and then.
    crate::test_clock::advance(CLOCK, 20_000);
    wifi.carrier();
    assert_eq!(board.borrow().running, Running::Nothing);
    for _ in 0..5 {
        crate::test_clock::advance(CLOCK, 5_000);
        wifi.carrier();
    }
    assert!(!wifi.carrier());
    drop(wifi);
    assert!(board.borrow().bus.0.lock().unwrap().live.is_empty());
}

/// What the card's firmware leaves when it fails.
fn fail(board: &Rc<RefCell<Board>>) {
    let mut held = board.borrow_mut();
    held.sram.insert(ERROR_TABLE, 1);
    held.sram.insert(ERROR_TABLE + 4, 0x1006);
    *held.registers.entry(0x08).or_default() |= 1 << 25;
}

/// Turns the driver takes before it asks the card, and the one in which it
/// does.
fn noticed(wifi: &mut Station) {
    for _ in 0..5 {
        wifi.carrier();
        let _ = wifi.transmit(&ip(0));
        crate::test_clock::advance(CLOCK, 5_000);
    }
}

/// A station on a card that starts again after a failure.
fn lasting() -> (Station, Rc<RefCell<Board>>) {
    let board = board(1);
    let mut radio = raise(&board).unwrap();
    radio.keep(image().leak());
    let wifi = station_of(radio, Secret::Psk(Zeroizing::new([0; 32])), &RULES);
    (wifi, board)
}

#[test]
fn a_lost_firmware_starts_again_and_the_link_comes_back() {
    let (mut wifi, board) = lasting();
    join(&mut wifi, &board);
    for round in 1..4 {
        fail(&board);
        noticed(&mut wifi);
        board.borrow_mut().taken.clear();
        assert!(!wifi.carrier());
        // What the guest sends meanwhile goes nowhere, and harms nothing.
        let _ = wifi.transmit(&ip(0));
        // The second time the runtime image fails too at first.
        if round == 2 {
            board.borrow_mut().crash = Some(0x18);
            assert!((0..20).any(|_| {
                wifi.carrier();
                board.borrow().running == Running::Nothing
            }));
            board.borrow_mut().crash = None;
        }
        join(&mut wifi, &board);
        assert_eq!(requests(&board.borrow()).len(), 1);
        assert_eq!(board.borrow().running, Running::Runtime);
        // Data both ways, on packet numbers from one again.
        while wifi.receive().unwrap().is_some() {}
        for number in 1..4 {
            let value = [0x45, 0, 0, 20, round, number];
            let down = data(
                LOCAL,
                10 + u16::from(number),
                [8, 0],
                &value,
                Some((0, number)),
            );
            board.borrow_mut().air.push_back((down, true));
            wifi.transmit(&ip(number)).unwrap();
            board.borrow_mut().pass();
            wifi.carrier();
            let came = wifi.receive().unwrap().map(|frame| frame[14..].to_vec());
            assert_eq!(came, Some(value.to_vec()), "{round} {number}");
        }
        let up = |board: &Board| -> Vec<u8> {
            let sent = board.taken.iter().filter(|taken| taken.frame[0] == 0x88);
            let sent = sent.filter(|taken| taken.frame[1] & 0x40 != 0);
            sent.map(|taken| taken.frame[26]).collect()
        };
        assert!(run(&mut wifi, &board, |_, board| up(board).len() >= 3));
        assert_eq!(up(&board.borrow())[..3], [1, 2, 3]);
    }
    drop(wifi);
    assert_eq!(board.borrow().running, Running::Nothing);
    assert!(board.borrow().bus.0.lock().unwrap().live.is_empty());
}

/// In a scan, a join, a handshake, or a start after another failure.
#[test]
fn a_firmware_lost_at_any_moment_starts_again() {
    let mut phases = Vec::new();
    for looks in (0..60).step_by(4) {
        let (mut wifi, board) = lasting();
        for _ in 0..2 {
            for _ in 0..looks {
                wifi.carrier();
                board.borrow_mut().pass();
                crate::test_clock::advance(CLOCK, 5_000);
            }
            let phase = wifi.radio().station().phase();
            if !phases.contains(&phase) {
                phases.push(phase);
            }
            fail(&board);
        }
        noticed(&mut wifi);
        board.borrow_mut().taken.clear();
        join(&mut wifi, &board);
        drop(wifi);
        assert!(board.borrow().bus.0.lock().unwrap().live.is_empty());
    }
    assert!(phases.len() > 2, "{phases:?}");
}

#[test]
fn a_card_that_never_confirms_its_stop_is_not_started_again() {
    let (mut wifi, board) = lasting();
    join(&mut wifi, &board);
    board.borrow_mut().stubborn = true;
    let before = board.borrow().commands.len();
    fail(&board);
    for _ in 0..300 {
        wifi.carrier();
        crate::test_clock::advance(CLOCK, 100_000);
    }
    assert!(!wifi.carrier());
    let held = board.borrow();
    let since = &held.commands[before..];
    assert!(since.iter().all(|(image, ..)| *image != Running::Init));
}

#[test]
fn frames_past_the_ring_keep_their_places() {
    let (mut wifi, board) = connected(1);
    let before = board.borrow().taken.len();
    for sent in 0..600 {
        wifi.transmit(&ip(0)).unwrap();
        wifi.carrier();
        board.borrow_mut().pass();
        let _ = sent;
    }
    assert!(run(&mut wifi, &board, |_, board| {
        board.taken.len() >= before + 600
    }));
}

#[test]
fn many_retries_climb_down_the_ladder() {
    let (mut wifi, board) = connected(1);
    let first = |board: &Board| word(board.sent(0x4e).last().unwrap(), 20).unwrap() & 0xff;
    let before = first(&board.borrow());
    board.borrow_mut().retries = 5;
    for _ in 0..40 {
        wifi.transmit(&ip(0)).unwrap();
        wifi.carrier();
        wifi.carrier();
    }
    assert!(first(&board.borrow()) < before);
}

#[test]
fn an_ap_without_802_11b_is_never_sent_its_rates() {
    let reach = |legacy| Reach {
        band: Band::Ghz2,
        legacy,
        ht: None,
        vht: None,
        width: 0,
        short_gi: false,
    };
    assert_eq!(reach(0xfff).slowest(), legacy(Band::Ghz2, 0, 1));
    assert_eq!(reach(0xff0).slowest(), legacy(Band::Ghz2, 4, 1));
}

#[test]
fn a_ladder_descends_from_the_fastest_and_ends_at_the_slowest() {
    let reach = Reach {
        band: Band::Ghz5,
        legacy: 0xff,
        ht: Some(0xff),
        vht: Some(0x3ff),
        width: 2,
        short_gi: true,
    };
    let rates = Adaptation::new(reach, None, 0);
    let table = rates.table();
    assert_eq!(table[0] & 0xf, 7);
    assert_eq!(table[0], table[1]);
    assert_eq!(table[15], legacy(Band::Ghz5, 0, 1));
    // Clean frames climb to the top, short guard interval included.
    let mut link = Trial::new(rates);
    link.go(200, |_| 0);
    assert_eq!(link.rates.table()[0] & 0x200f, 0x2009);
    // An AP that hears nothing but the slowest rates.
    link.go(400, |rate| if rate & 0x0400_0100 != 0 { 100 } else { 0 });
    assert_eq!(link.rates.table()[0] & 0xf, 0);
    link.go(4000, |_| 0);
    assert_eq!(link.rates.table()[0] & 0x200f, 0x2009);
}

/// A link of 1 ms frames, and the share of tries each rate loses.
struct Trial {
    rates: Adaptation,
    now: u64,
    dice: u32,
    /// The time the frames' rates took, in microseconds of 1500 bytes.
    spent: u64,
    /// How often the table changed.
    changes: u32,
}

impl Trial {
    fn new(rates: Adaptation) -> Self {
        Self {
            rates,
            now: 0,
            dice: 1,
            spent: 0,
            changes: 0,
        }
    }

    fn loses(&mut self, percent: u32) -> bool {
        self.dice = self
            .dice
            .wrapping_mul(0x0019_660d)
            .wrapping_add(0x3c6e_f35f);
        (self.dice >> 16) % 100 < percent
    }

    fn go(&mut self, frames: u32, loss: impl Fn(u32) -> u32) {
        for _ in 0..frames {
            self.now += 1000;
            let table = self.rates.table();
            let kept = table.iter().position(|&rate| !self.loses(loss(rate)));
            let passage = Passage {
                retries: kept.unwrap_or(15) as u8,
                acknowledged: kept.is_some(),
                blocked: false,
                color: self.rates.color(),
            };
            self.changes += u32::from(self.rates.record(passage, self.now));
            // 20 MHz: 6.5, 13, 19.5, 26, 39, 52, 58.5 and 65 Mb/s.
            const TENTHS: [u64; 8] = [65, 130, 195, 260, 390, 520, 585, 650];
            for rate in &table[..=usize::from(passage.retries)] {
                let speed = if rate & 0x100 != 0 {
                    TENTHS[(rate & 7) as usize]
                } else {
                    60
                };
                self.spent += 100 + 120_000 / speed;
            }
        }
    }

    fn mcs(&self) -> u32 {
        self.rates.table()[0] & 0xf
    }
}

/// A phone's 2.4 GHz: one stream on 20 MHz.
fn phone() -> Adaptation {
    let reach = Reach {
        band: Band::Ghz2,
        legacy: 0xfff,
        ht: Some(0xff),
        vht: None,
        width: 0,
        short_gi: true,
    };
    Adaptation::new(reach, None, 0)
}

#[test]
fn losses_that_no_rate_escapes_leave_a_link_fast() {
    for (percent, seldom, usual) in [(10, 0, 6.5), (25, 0, 6.0), (40, 8, 5.0), (55, 40, 4.5)] {
        let mut link = Trial::new(phone());
        link.go(500, |_| percent);
        let mut slow = 0;
        let mut sum = 0;
        for _ in 0..400 {
            link.go(25, |_| percent);
            slow += u32::from(link.mcs() < 4);
            sum += link.mcs();
        }
        assert!(
            slow <= seldom,
            "{percent} %: {slow} times of 400 under MCS 4"
        );
        let mean = f64::from(sum) / 400.0;
        assert!(mean >= usual, "{percent} %: MCS {mean} on average");
    }
}

#[test]
fn a_link_settles_on_the_rate_its_ap_hears_best() {
    for best in 0..8 {
        let mut link = Trial::new(phone());
        let loss = |rate: u32| {
            if rate & 0x100 != 0 && rate & 7 > best {
                90
            } else {
                5
            }
        };
        link.go(3000, loss);
        let mut on = 0;
        for _ in 0..400 {
            link.go(25, loss);
            on += u32::from(link.mcs() == best);
        }
        assert!(on >= 340, "MCS {best}: {on} times of 400");
    }
}

/// The link up for as long as less power waits for, its AP heard all along.
fn steady(wifi: &mut Station, board: &Rc<RefCell<Board>>) {
    for _ in 0..60 {
        let mut held = board.borrow_mut();
        let beacon = held.beacon();
        held.hear(&beacon, false);
        drop(held);
        assert!(wifi.carrier());
        crate::test_clock::advance(CLOCK, 100_000);
    }
}

#[test]
fn a_link_is_joined_at_full_power_beside_an_awake_bluetooth() {
    let board = board(6);
    let mut wifi = station(&board);
    let mut notice = [0; 40];
    notice[32] = 1;
    board.borrow_mut().signal = 40;
    board.borrow_mut().notify(0xce, &notice);
    join(&mut wifi, &board);
    for _ in 0..40 {
        let mut held = board.borrow_mut();
        let beacon = held.beacon();
        held.hear(&beacon, false);
        drop(held);
        assert!(wifi.carrier());
        crate::test_clock::advance(CLOCK, 100_000);
    }
    assert!(board.borrow().sent(0x5c).is_empty());
    steady(&mut wifi, &board);
    assert_eq!(board.borrow().sent(0x5c).len(), 1);
}

#[test]
fn frames_go_at_less_power_beside_an_awake_bluetooth() {
    let (mut wifi, board) = connected(6);
    steady(&mut wifi, &board);
    let mut tell = |activity: u8, table: u8, signal: u8, beacons: u32| {
        let mut notice = [0; 40];
        notice[24] = table;
        notice[32] = activity;
        board.borrow_mut().notify(0xce, &notice);
        for _ in 0..beacons {
            let mut held = board.borrow_mut();
            held.signal = signal;
            let beacon = held.beacon();
            held.hear(&beacon, false);
            drop(held);
            wifi.carrier();
        }
        wifi.carrier();
        let held = board.borrow();
        held.sent(0x5c)
            .iter()
            .map(|told| word(told, 0).unwrap())
            .collect::<Vec<_>>()
    };
    // BT_ON_NO_CONNECTION beside a phone on the desk, by the tight table.
    assert_eq!(tell(0, 0, 40, 1), []);
    assert_eq!(tell(1, 0, 40, 1), [0x80]);
    assert_eq!(tell(3, 0, 40, 5), [0x80]);
    // The loose table lets Bluetooth receive anyway.
    assert_eq!(tell(3, 1, 40, 1), [0x80, 0]);
    assert_eq!(tell(3, 0, 40, 1), [0x80, 0, 0x80]);
    // Further away, the AP needs all of it; in between, what was stays.
    assert_eq!(tell(3, 0, 64, 60), [0x80, 0, 0x80]);
    assert_eq!(tell(3, 0, 70, 60), [0x80, 0, 0x80, 0]);
    assert_eq!(tell(3, 0, 64, 60), [0x80, 0, 0x80, 0]);
    let (mut wifi, board) = connected(44);
    steady(&mut wifi, &board);
    let mut notice = [0; 40];
    notice[32] = 3;
    board.borrow_mut().notify(0xce, &notice);
    wifi.carrier();
    assert!(board.borrow().sent(0x5c).is_empty());
}

#[test]
fn a_firmware_that_fails_on_less_power_is_told_of_it_once() {
    let (mut wifi, board) = lasting();
    join(&mut wifi, &board);
    let wake = |wifi: &mut Station| {
        let mut notice = [0; 40];
        notice[32] = 1;
        let mut held = board.borrow_mut();
        held.notify(0xce, &notice);
        held.signal = 40;
        let beacon = held.beacon();
        held.hear(&beacon, false);
        drop(held);
        noticed(wifi);
    };
    steady(&mut wifi, &board);
    board.borrow_mut().crash = Some(0x5c);
    wake(&mut wifi);
    assert!(!wifi.carrier());
    board.borrow_mut().taken.clear();
    join(&mut wifi, &board);
    steady(&mut wifi, &board);
    let before = board.borrow().commands.len();
    for _ in 0..5 {
        wake(&mut wifi);
        assert!(wifi.carrier());
    }
    let held = board.borrow();
    let since = &held.commands[before..];
    assert!(since.iter().all(|(_, _, command, _)| *command != 0x5c));
}

#[test]
fn a_frame_nothing_could_bring_leaves_the_rates_alone() {
    let mut link = Trial::new(phone());
    link.go(200, |_| 0);
    let table = link.rates.table();
    let mut lose = |retries, blocked, color: u8| {
        let color = (link.rates.color() + color) & 7;
        let acknowledged = color != link.rates.color();
        let passage = Passage {
            retries,
            acknowledged,
            blocked,
            color,
        };
        for _ in 0..200 {
            assert!(!link.rates.record(passage, link.now));
        }
        assert_eq!(link.rates.table(), table);
    };
    // The AP was away, Bluetooth had the air, and another table's frame.
    lose(15, false, 0);
    lose(0, true, 0);
    lose(6, false, 1);
    // A firmware that never tells the color is heeded after all.
    let passage = Passage {
        retries: 6,
        acknowledged: true,
        blocked: false,
        color: link.rates.color() ^ 4,
    };
    let heeded = (0..300).any(|_| link.rates.record(passage, link.now));
    assert!(heeded);
}

#[test]
fn a_link_that_rested_starts_over() {
    let mut link = Trial::new(phone());
    link.go(400, |rate| if rate & 0x100 != 0 { 100 } else { 0 });
    assert_eq!(link.mcs(), 0);
    link.now += 6_000_000;
    link.go(1, |_| 0);
    assert_eq!(link.mcs(), 5);
    link.go(100, |_| 0);
    assert_eq!(link.mcs(), 7);
}

#[test]
fn the_card_keeps_the_station_to_its_own_channels() {
    let mut factory = super::nvm::Factory {
        version: 1,
        address: Mac(LOCAL),
        band_2ghz: true,
        band_5ghz: true,
        ht: true,
        vht: true,
        channels: profile().to_vec(),
    };
    let at = |band, number| crate::wifi::Channel {
        band,
        number,
        frequency_mhz: 0,
    };
    use crate::wifi::regulatory::channel::{NO_HT40MINUS, NO_HT40PLUS, NO_IR, RADAR};
    assert_eq!(factory.restrict(at(Band::Ghz5, 165), 0), None);
    let one = factory.restrict(at(Band::Ghz2, 1), 0).unwrap();
    assert_eq!(one & (NO_HT40PLUS | NO_HT40MINUS | NO_IR), NO_HT40MINUS);
    let twelve = factory.restrict(at(Band::Ghz2, 12), 0).unwrap();
    assert_ne!(twelve & NO_IR, 0);
    let wide = factory.restrict(at(Band::Ghz5, 40), 0).unwrap();
    assert_eq!(wide & (NO_HT40PLUS | NO_HT40MINUS), NO_HT40PLUS);
    let radar = factory.restrict(at(Band::Ghz5, 100), 0).unwrap();
    assert_eq!(radar & (RADAR | NO_IR), RADAR | NO_IR);
    factory.band_5ghz = false;
    assert_eq!(factory.restrict(at(Band::Ghz5, 40), 0), None);
}

#[test]
fn a_scan_asks_by_name_from_the_last() {
    let channel = crate::wifi::Channel {
        band: Band::Ghz2,
        number: 6,
        frequency_mhz: 2437,
    };
    let names = [b"one".to_vec(), Vec::new()];
    let scan = wire::Scan {
        channels: &[channel],
        names: &names,
        address: Mac(LOCAL),
        associated: false,
        elements: [&[1, 1, 2, 3, 1, 0], &[1, 1, 12], &[]],
    };
    let bytes = scan.encode().unwrap();
    // iwl_scan_req_lmac's fixed part, 20 names, 40 channels, the probe.
    assert_eq!(bytes.len(), 56 + 680 + 28 + 480 + 16 + 512);
    // The dwells: longer on an active channel while no link waits.
    assert_eq!(bytes[4..9], [1, 30, 110, 44, 90]);
    let waited = wire::Scan {
        associated: true,
        ..scan
    };
    assert_eq!(waited.encode().unwrap()[4..9], [1, 10, 110, 44, 90]);
    assert_eq!(bytes[56..58], [0, 0]);
    assert_eq!(bytes[90..95], [0, 3, b'o', b'n', b'e']);
    let list = 56 + 680 + 28;
    assert_eq!(word(&bytes, list), Some(1 << 28 | 0b110));
    assert_eq!(half(&bytes, list + 4), Some(6));
    let probe = list + 480;
    assert_eq!(
        bytes[probe..probe + 16],
        [0, 0, 26, 0, 26, 0, 6, 0, 32, 0, 3, 0, 35, 0, 0, 0]
    );
    assert_eq!(bytes[probe + 16], 0x40);
}

#[test]
fn a_key_is_given_and_taken_back_as_linux_does() {
    // STA_KEY_FLG_CCM and STA_KEY_FLG_WEP_KEY_MAP.
    let given = wire::key(4, 0, false, false, Some(&[7; 16]));
    assert_eq!(given.len(), 64);
    assert_eq!(given[..4], [0, 4, 0x0a, 0]);
    assert_eq!(given[4..20], [7; 16]);
    // STA_KEY_NOT_VALID and STA_KEY_FLG_WEP_KEY_MAP, for the group's key 1.
    let taken = wire::key(1, 1, true, false, None);
    assert_eq!(taken.len(), 64);
    assert_eq!(taken[..4], [0, 1, 0x08, 0x49]);
    assert!(taken[4..].iter().all(|&byte| byte == 0));
}

/// The released image, whose layout everything above assumes.
#[test]
#[ignore = "oracle: STELA_IWLWIFI_IMAGES"]
fn the_released_image_holds_what_the_bring_up_reads() {
    let root = std::env::var("STELA_IWLWIFI_IMAGES").expect("actual pinned image directory");
    let bytes = std::fs::read(std::path::Path::new(&root).join(super::FIRMWARE)).unwrap();
    let firmware = Firmware::parse(&bytes).unwrap();
    firmware.require_api(super::FIRMWARE_API).unwrap();
    assert_eq!(firmware.phy_sku(), Some(0x0033_0018));
    for (kind, last) in [(ImageKind::Runtime, 69268), (ImageKind::Init, 27856)] {
        let sections: Vec<_> = firmware
            .sections()
            .iter()
            .filter(|section| section.image == kind)
            .take_while(|section| section.offset != 0xffff_cccc)
            .map(|section| (section.offset, section.data.len()))
            .collect();
        assert_eq!(
            sections,
            [(0x80_0000, 98304), (0, 196_608), (0x4_0000, last)]
        );
    }
    // Neither UMAC_SCAN nor TLC_OFFLOAD, and DQA.
    assert!(!firmware.supports_capability(2) && !firmware.supports_capability(43));
    assert!(firmware.supports_capability(12));
    // What would lengthen the binding and the channel, and replace TIME_EVENT.
    for later in [39, 48, 54] {
        assert!(!firmware.supports_capability(later), "capability {later}");
    }
    // `mcc::Request::current`'s source, and what sizes ADD_STA, its keys, the
    // quota, the power reduction and the beacon filter.
    assert!(firmware.supports_api(9));
    for later in [29, 30, 35, 38, 45, 47] {
        assert!(!firmware.supports_api(later), "API {later}");
    }
    // The versions of what `wire` encodes.
    for (command, version) in [
        (0x08, 1),
        (0x17, 1),
        (0x18, 7),
        (0x1d, 1),
        (0x28, 3),
        (0x29, 2),
        (0x2b, 1),
        (0x2c, 1),
        (0x4e, 2),
        (0x51, 1),
        (0x88, 2),
        (0x9b, 6),
        (0x9f, 4),
        (0xa9, 1),
        (0xd1, 3),
        (0xd2, 3),
    ] {
        let known = firmware.command_version(0, command).unwrap();
        assert_eq!(known.command_version, version, "{command:#x}");
    }
}
