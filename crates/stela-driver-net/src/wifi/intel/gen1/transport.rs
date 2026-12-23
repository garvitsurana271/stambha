// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2003-2014, 2018-2026 Intel Corporation
// Copyright (C) 2013-2015 Intel Mobile Communications GmbH
// Copyright (C) 2016-2017 Intel Deutschland GmbH
//! The memory the card and the host share: one receive ring, a command queue
//! and the queues of frames. `pcie/gen1_2/{rx,tx}.c`, polled.
//!
//! The card holds every buffer from [`Transport::start`] until
//! [`Transport::stop`] confirmed that it stopped, and only then may their
//! memory go. A card that never confirms keeps it.
use super::{
    super::{boot::BootIo, dma::Chunk},
    card::{COPY_BYTES, Card, QUEUES, Shared},
    wire::{self, Transmission, Transmitted, half, id, word},
};
use crate::bus::dma::{
    mapping::{Direction, DmaDomain},
    memory::PageSource,
};
use alloc::{collections::VecDeque, format, string::String, sync::Arc, vec::Vec};

type Result<T> = core::result::Result<T, String>;
/// The firmware's answer to a command, or the error it refused it with.
pub(super) type Answer = core::result::Result<Vec<u8>, u32>;

/// `TFD_QUEUE_SIZE_MAX` descriptors of 128 bytes to a queue.
const DESCRIPTORS: usize = 256;
const DESCRIPTOR_BYTES: usize = 128;
/// The first bytes of a command, which a descriptor names apart:
/// `IWL_FIRST_TB_SIZE`, into which the card writes back.
const FIRST_BYTES: usize = 20;
/// `TFD_CMD_SLOTS`, one page each.
const COMMANDS: usize = 32;
const COMMAND_BYTES: usize = 4096;
/// The most a command carries behind its own header.
const COMMAND_ROOM: usize = COMMAND_BYTES - 8;

/// Frames on their way, in the order their queue sends them.
const FRAMES: usize = 256;
const FRAME_BYTES: usize = 2048;
const FRAMES_PER_CHUNK: usize = 128;
/// `IWL_FRAME_LIMIT`: what one queue may hold.
const QUEUE_LIMIT: u8 = 64;

/// `RX_QUEUE_SIZE` buffers of 4 KiB.
const BUFFERS: usize = 256;
const BUFFER_BYTES: usize = 4096;
const BUFFERS_PER_CHUNK: usize = 64;

/// The shared page's parts: receive descriptors, receive status, keep-warm
/// and the byte counts of every queue.
const STATUS_AT: usize = 1024;
const KEEP_WARM_AT: usize = 4096;
const COUNTS_AT: usize = 8192;
const COUNTS_BYTES: usize = 640;
const SHARED_BYTES: usize = COUNTS_AT + COUNTS_BYTES * QUEUES as usize;

/// The queues that carry anything: `IWL_MVM_DQA_AUX_QUEUE`, the first
/// management queue and one data queue per TID.
pub(super) const COMMAND_QUEUE: u8 = 0;
pub(super) const SCAN_QUEUE: u8 = 1;
pub(super) const MANAGEMENT_QUEUE: u8 = 5;
pub(super) const FIRST_DATA_QUEUE: u8 = 10;
const USED: [u8; 11] = [
    COMMAND_QUEUE,
    SCAN_QUEUE,
    MANAGEMENT_QUEUE,
    10,
    11,
    12,
    13,
    14,
    15,
    16,
    17,
];

/// `HOST_COMPLETE_TIMEOUT`.
const COMMAND_US: u32 = 2_000_000;
const LOOK_US: u32 = 10;
/// `MVM_UCODE_ALIVE_TIMEOUT`.
const ALIVE_US: u32 = 2_000_000;
/// `FH_RSCSR_FRAME_INVALID`, after the last packet of a buffer.
const NO_PACKET: u32 = 0x5555_0000;

/// One packet of the firmware's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Notice {
    pub command: u8,
    pub group: u8,
    pub data: Vec<u8>,
}

/// A frame's end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sent {
    pub queue: u8,
    /// The report number its sender asked for.
    pub report: Option<u8>,
    pub outcome: Transmitted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Event {
    Notice(Notice),
    Sent(Sent),
}

struct Slot {
    buffer: u16,
    report: Option<u8>,
}

struct Queue {
    ring: Chunk,
    write: u8,
    read: u8,
    slots: Vec<Option<Slot>>,
    on: bool,
}

impl Queue {
    fn waiting(&self) -> u8 {
        self.write.wrapping_sub(self.read)
    }
}

struct Memory {
    shared: Chunk,
    /// The ring of every queue that carries nothing.
    idle: Chunk,
    bounce: Chunk,
    commands: Chunk,
    frames: Vec<Chunk>,
    buffers: Vec<Chunk>,
    queues: Vec<(u8, Queue)>,
}

impl Memory {
    fn chunks(&mut self) -> impl Iterator<Item = &mut Chunk> {
        [
            &mut self.shared,
            &mut self.idle,
            &mut self.bounce,
            &mut self.commands,
        ]
        .into_iter()
        .chain(&mut self.frames)
        .chain(&mut self.buffers)
        .chain(self.queues.iter_mut().map(|(_, queue)| &mut queue.ring))
    }
}

pub(super) struct Transport<Q: BootIo> {
    pub(super) card: Card<Q>,
    memory: Option<Memory>,
    shared: Shared,
    /// The next receive buffer to look at, and the last given back.
    next: u32,
    offered: u32,
    command: u8,
    free: Vec<u16>,
    events: VecDeque<Event>,
    /// The card may still reach the host's memory.
    running: bool,
    /// Where the firmware leaves word of its own failure.
    error_table: u32,
}

fn dma(error: super::super::dma::Error) -> String {
    format!("shared memory: {error:?}")
}

/// A `iwl_tfd` of `pieces`.
fn descriptor(pieces: &[(u64, usize)]) -> [u8; DESCRIPTOR_BYTES] {
    let mut bytes = [0; DESCRIPTOR_BYTES];
    bytes[3] = pieces.len() as u8;
    for (at, &(address, length)) in pieces.iter().enumerate() {
        let entry = &mut bytes[4 + 6 * at..][..6];
        entry[..4].copy_from_slice(&(address as u32).to_le_bytes());
        let tail = ((address >> 32) as u16 & 0xf) | ((length as u16) << 4);
        entry[4..].copy_from_slice(&tail.to_le_bytes());
    }
    bytes
}

impl<Q: BootIo> Transport<Q> {
    pub(super) fn new(io: Q, pages: &dyn PageSource, domain: &Arc<dyn DmaDomain>) -> Result<Self> {
        let card = Card::new(io)?;
        let allocate = |bytes: usize| {
            let chunk = Chunk::allocate(
                pages,
                domain.clone(),
                &alloc::vec![0; bytes],
                Direction::Bidirectional,
            )
            .map_err(dma)?;
            let region = chunk.region();
            // A descriptor holds 36 bits of an address.
            if (region.address + region.bytes as u64) >> 36 != 0 {
                return Err(format!(
                    "shared memory at {:#x}, past what the card reaches",
                    region.address
                ));
            }
            Ok(chunk)
        };
        let ring = DESCRIPTORS * DESCRIPTOR_BYTES;
        let shared_page = allocate(SHARED_BYTES)?;
        let idle = allocate(ring)?;
        let mut rings = [idle.region().address; QUEUES as usize];
        let mut queues = Vec::with_capacity(USED.len());
        for queue in USED {
            let ring = allocate(ring)?;
            rings[usize::from(queue)] = ring.region().address;
            queues.push((
                queue,
                Queue {
                    ring,
                    write: 0,
                    read: 0,
                    slots: (0..DESCRIPTORS).map(|_| None).collect(),
                    on: false,
                },
            ));
        }
        let page = shared_page.region().address;
        let shared = Shared {
            keep_warm: page + KEEP_WARM_AT as u64,
            rings,
            byte_counts: page + COUNTS_AT as u64,
            receive_ring: page,
            receive_status: page + STATUS_AT as u64,
        };
        let memory = Memory {
            shared: shared_page,
            idle,
            bounce: allocate(COPY_BYTES)?,
            commands: allocate(COMMANDS * COMMAND_BYTES)?,
            frames: (0..FRAMES / FRAMES_PER_CHUNK)
                .map(|_| allocate(FRAMES_PER_CHUNK * FRAME_BYTES))
                .collect::<Result<_>>()?,
            buffers: (0..BUFFERS / BUFFERS_PER_CHUNK)
                .map(|_| allocate(BUFFERS_PER_CHUNK * BUFFER_BYTES))
                .collect::<Result<_>>()?,
            queues,
        };
        Ok(Self {
            card,
            memory: Some(memory),
            shared,
            next: 0,
            offered: 0,
            command: 0,
            free: Vec::new(),
            events: VecDeque::new(),
            running: false,
            error_table: 0,
        })
    }

    fn memory(&self) -> Result<&Memory> {
        self.memory
            .as_ref()
            .ok_or_else(|| String::from("the card was retired"))
    }

    fn queue(&mut self, queue: u8) -> Result<&mut Queue> {
        self.memory
            .as_mut()
            .and_then(|memory| memory.queues.iter_mut().find(|(known, _)| *known == queue))
            .map(|(_, queue)| queue)
            .ok_or_else(|| format!("no queue {queue}"))
    }

    /// Load an image, run it and wait for its ALIVE.
    pub(super) fn start<'a>(
        &mut self,
        sections: impl Iterator<Item = (u32, &'a [u8])>,
        phy_sku: u32,
    ) -> Result<()> {
        if self.running {
            return Err(String::from("an image already runs"));
        }
        self.next = 0;
        self.command = 0;
        self.events.clear();
        self.free = (0..FRAMES as u16).rev().collect();
        self.error_table = 0;
        let memory = self
            .memory
            .as_mut()
            .ok_or_else(|| String::from("the card was retired"))?;
        for (_, queue) in &mut memory.queues {
            queue.write = 0;
            queue.read = 0;
            queue.on = false;
            queue.slots.iter_mut().for_each(|slot| *slot = None);
        }
        let mut entries = Vec::with_capacity(BUFFERS * 4);
        for chunk in &memory.buffers {
            let base = chunk.region().address;
            for at in 0..BUFFERS_PER_CHUNK {
                let address = base + (at * BUFFER_BYTES) as u64;
                entries.extend_from_slice(&((address >> 8) as u32).to_le_bytes());
            }
        }
        // SAFETY: the card runs nothing yet: it was never started, or its
        // stop was confirmed.
        unsafe {
            memory.shared.write_owned(0, &entries).map_err(dma)?;
            memory
                .shared
                .write_owned(STATUS_AT, &alloc::vec![0; SHARED_BYTES - STATUS_AT])
                .map_err(dma)?;
        }
        self.card.claim()?;
        let memory = self
            .memory
            .as_mut()
            .ok_or_else(|| String::from("the card was retired"))?;
        memory.chunks().for_each(Chunk::expose);
        self.running = true;
        self.card.begin(&self.shared, phy_sku)?;
        self.offered = BUFFERS as u32 - 1;
        self.card.offer(self.offered)?;
        for (target, bytes) in sections {
            for (at, piece) in bytes.chunks(COPY_BYTES).enumerate() {
                let bounce = &self.memory()?.bounce;
                let source = bounce.region().address;
                // SAFETY: the card took the piece before, `copy` said so.
                unsafe { bounce.write_owned(0, piece) }.map_err(dma)?;
                self.card.copy(
                    target + (at * COPY_BYTES) as u32,
                    source,
                    piece.len() as u32,
                )?;
            }
        }
        self.card.run()?;
        let alive = self.wait_for(ALIVE_US, "ALIVE", |notice| notice.command == id::ALIVE)?;
        // `iwl_alive_fn`: IWL_ALIVE_STATUS_OK.
        if half(&alive.data, 0) != Some(0xcafe) {
            return Err(format!(
                "the firmware is alive in a wrong state ({:#06x?})",
                half(&alive.data, 0)
            ));
        }
        self.error_table = word(&alive.data, 20).unwrap_or(0);
        self.card.start_scheduler(&self.shared)?;
        self.queue(COMMAND_QUEUE)?.on = true;
        Ok(())
    }

    /// `iwl_trans_stop_device`. On success nothing of the card's reaches
    /// memory any more.
    pub(super) fn stop(&mut self) -> Result<()> {
        if self.running {
            if let Err(error) = self.card.stop() {
                // A reset of the whole function stops it as surely.
                match self.card.io.reset_function() {
                    Ok(true) => {}
                    _ => return Err(error),
                }
            }
            self.running = false;
            // What commands and frames held of keys.
            if let Some(memory) = &self.memory {
                for chunk in memory.frames.iter().chain([&memory.commands]) {
                    // SAFETY: the card just stopped.
                    unsafe { chunk.write_owned(0, &alloc::vec![0; chunk.region().bytes]) }
                        .map_err(dma)?;
                }
            }
        }
        Ok(())
    }

    /// The firmware's own account of why it stopped, `iwl_mvm_dump_nic_error_log`.
    pub(super) fn explain(&mut self, error: String) -> String {
        if self.error_table < 0x80_0000 {
            return error;
        }
        match self.card.read_memory::<30>(self.error_table) {
            Ok(log) if log[0] != 0 => format!(
                "{error}: assert {:#010x} data {:#x} {:#x} {:#x} at {:#x}, command {:#010x}, last {:#x}",
                log[1], log[7], log[8], log[9], log[4], log[23], log[29]
            ),
            _ => error,
        }
    }

    /// `iwl_trans_send_cmd`, answered: the reply's bytes.
    pub(super) fn send(&mut self, command: u8, data: &[u8]) -> Result<Answer> {
        self.exchange(command, 0, data)
    }

    /// A command of `iwl_cmd_groups`.
    pub(super) fn send_wide(&mut self, (group, command): (u8, u8), data: &[u8]) -> Result<Answer> {
        self.exchange(command, group, data)
    }

    fn exchange(&mut self, command: u8, group: u8, data: &[u8]) -> Result<Answer> {
        if data.len() > COMMAND_ROOM {
            return Err(format!("command {command:#x} of {} bytes", data.len()));
        }
        if !self.running {
            return Err(format!("command {command:#x} to a stopped card"));
        }
        let index = self.command;
        let slot = usize::from(index) % COMMANDS;
        let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(8 + data.len()));
        bytes.extend_from_slice(&[command, group, index, COMMAND_QUEUE]);
        if group != 0 {
            bytes.extend_from_slice(&(data.len() as u16).to_le_bytes());
            bytes.extend_from_slice(&[0, 0]);
        }
        bytes.extend_from_slice(data);
        let memory = self.memory()?;
        let address = memory.commands.region().address + (slot * COMMAND_BYTES) as u64;
        let first = bytes.len().min(FIRST_BYTES);
        let mut pieces = alloc::vec![(address, first)];
        if bytes.len() > first {
            pieces.push((address + first as u64, bytes.len() - first));
        }
        // SAFETY: every command waits for its answer, so the card holds
        // neither this slot nor this descriptor.
        unsafe {
            memory
                .commands
                .write_owned(slot * COMMAND_BYTES, &bytes)
                .map_err(dma)?;
        }
        let descriptor = descriptor(&pieces);
        let queue = self.queue(COMMAND_QUEUE)?;
        // SAFETY: as above.
        unsafe {
            queue
                .ring
                .write_owned(usize::from(index) * DESCRIPTOR_BYTES, &descriptor)
                .map_err(dma)?;
        }
        self.command = index.wrapping_add(1);
        self.card
            .advance(COMMAND_QUEUE.into(), self.command.into())?;
        let mut answer = None;
        let mut waited = 0;
        while answer.is_none() {
            self.take(true, Some((index, &mut answer)))?;
            if answer.is_some() {
                break;
            }
            if waited >= COMMAND_US {
                let cause = self.card.read(super::card::INT)?;
                return Err(format!(
                    "no answer to command {group:#x}/{command:#x} (INT {cause:#010x})"
                ));
            }
            self.card.wait(LOOK_US)?;
            waited += LOOK_US;
        }
        if matches!(command, id::ADD_STA_KEY) {
            // SAFETY: the card answered, so it has read the slot.
            unsafe {
                self.memory()?
                    .commands
                    .write_owned(slot * COMMAND_BYTES, &alloc::vec![0; bytes.len()])
                    .map_err(dma)?;
            }
        }
        let (answered, flags, data) = answer.unwrap_or((command, 0, Vec::new()));
        // REPLY_ERROR, or IWL_CMD_FAILED_MSK of a command without a group.
        if answered == id::ERROR || (group == 0 && flags & 0x40 != 0) {
            return Ok(Err(word(&data, 0).unwrap_or(0)));
        }
        Ok(Ok(data))
    }

    /// Wait for the first notice `wanted`, leaving the others in turn.
    pub(super) fn wait_for(
        &mut self,
        microseconds: u32,
        what: &str,
        wanted: impl Fn(&Notice) -> bool,
    ) -> Result<Notice> {
        let mut waited = 0;
        loop {
            let found = self
                .events
                .iter()
                .position(|event| matches!(event, Event::Notice(notice) if wanted(notice)));
            if let Some(Event::Notice(notice)) = found.and_then(|at| self.events.remove(at)) {
                return Ok(notice);
            }
            if waited >= microseconds {
                let cause = self.card.read(super::card::INT)?;
                return Err(format!(
                    "no {what} within {} ms (INT {cause:#010x})",
                    microseconds / 1000
                ));
            }
            self.card.wait(LOOK_US)?;
            waited += LOOK_US;
            self.look()?;
        }
    }

    pub(super) fn next_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// Whatever the card wrote since the last look, and what it interrupted
    /// for, which says that it failed.
    pub(super) fn look(&mut self) -> Result<()> {
        self.take(true, None)
    }

    /// [`Self::look`] in memory alone. A link in L1 wakes for the read of a
    /// register, and the processor waits meanwhile.
    pub(super) fn glance(&mut self) -> Result<()> {
        self.take(false, None)
    }

    /// `iwl_pcie_rx_handle`, after the interrupt's causes if `ask`.
    /// `awaited` is the command an answer is due to.
    #[expect(clippy::type_complexity)]
    fn take(
        &mut self,
        ask: bool,
        mut awaited: Option<(u8, &mut Option<(u8, u8, Vec<u8>)>)>,
    ) -> Result<()> {
        if !self.running {
            return Err(String::from("the card is stopped"));
        }
        if ask {
            self.card.causes()?;
        }
        // SAFETY: the card writes this halfword whole, on a coherent bus.
        let closed = unsafe { self.memory()?.shared.read16_coherent(STATUS_AT) }.map_err(dma)?;
        let closed = u32::from(closed & 0xfff) % BUFFERS as u32;
        while self.next != closed {
            let buffer = self.next as usize;
            self.next = (self.next + 1) % BUFFERS as u32;
            let at = (buffer % BUFFERS_PER_CHUNK) * BUFFER_BYTES;
            let chunk = &self.memory()?.buffers[buffer / BUFFERS_PER_CHUNK];
            // SAFETY: the card closed this buffer, and is given it again only
            // below.
            let bytes = unsafe { chunk.read_completed(at..at + BUFFER_BYTES) }.map_err(dma)?;
            self.packets(&bytes, &mut awaited)?;
        }
        // `iwl_pcie_rxq_inc_wr_ptr`, in eights.
        let last = (self.next + BUFFERS as u32 - 1) % BUFFERS as u32;
        if last & !7 != self.offered & !7 {
            self.offered = last;
            self.card.offer(last)?;
        }
        Ok(())
    }

    #[expect(clippy::type_complexity)]
    fn packets(
        &mut self,
        buffer: &[u8],
        awaited: &mut Option<(u8, &mut Option<(u8, u8, Vec<u8>)>)>,
    ) -> Result<()> {
        let mut at = 0;
        while let Some(length) = word(buffer, at) {
            if length == NO_PACKET {
                break;
            }
            let bytes = (length & 0x3fff) as usize;
            let Some(packet) = buffer.get(at + 4..at + 4 + bytes).filter(|p| p.len() >= 4) else {
                break;
            };
            let (header, data) = packet.split_at(4);
            let (command, group) = (header[0], header[1]);
            let (index, queue) = (header[2], header[3]);
            at = (at + 4 + bytes).next_multiple_of(0x40);
            // SEQ_RX_FRAME marks what answers nothing.
            if queue & 0x80 == 0 && command == id::TX {
                self.sent(queue & 0x1f, data)?;
            } else if queue & 0x80 == 0 && queue & 0x1f == COMMAND_QUEUE {
                match awaited {
                    Some((wanted, answer)) if *wanted == index => {
                        **answer = Some((command, group, data.to_vec()));
                    }
                    // The answer to a command given up on.
                    _ => {}
                }
            } else {
                self.events.push_back(Event::Notice(Notice {
                    command,
                    group,
                    data: data.to_vec(),
                }));
            }
        }
        Ok(())
    }

    /// `iwl_mvm_rx_tx_cmd_single` and `iwl_trans_reclaim`.
    fn sent(&mut self, queue: u8, data: &[u8]) -> Result<()> {
        let outcome =
            Transmitted::parse(data).ok_or_else(|| String::from("a short transmit response"))?;
        let Ok(state) = self.queue(queue) else {
            return Ok(());
        };
        // `iwl_txq_used`: an index past what the queue holds frees nothing.
        let done = outcome.next.wrapping_sub(state.read);
        if done > state.waiting() {
            return Ok(());
        }
        let mut freed = Vec::new();
        for _ in 0..done {
            let at = state.read;
            state.read = at.wrapping_add(1);
            if let Some(slot) = state.slots[usize::from(at)].take() {
                freed.push((at, slot));
            }
        }
        for (at, slot) in freed {
            self.free.push(slot.buffer);
            self.count(queue, at, 1)?;
            self.events.push_back(Event::Sent(Sent {
                queue,
                report: slot.report,
                outcome,
            }));
        }
        Ok(())
    }

    /// The byte count of `queue`'s descriptor `at`, twice for the first ones.
    fn count(&mut self, queue: u8, at: u8, value: u16) -> Result<()> {
        let base = COUNTS_AT + COUNTS_BYTES * usize::from(queue);
        let shared = &self.memory()?.shared;
        let mut entries = alloc::vec![usize::from(at)];
        if at < 64 {
            entries.push(256 + usize::from(at));
        }
        for entry in entries {
            // SAFETY: the card reads a count only between the doorbell that
            // follows it and the response that frees its descriptor.
            unsafe { shared.write_owned(base + 2 * entry, &value.to_le_bytes()) }.map_err(dma)?;
        }
        Ok(())
    }

    /// `iwl_trans_txq_enable_cfg` without a scheduler configuration, which
    /// the firmware then takes by command. The sequence number it starts at.
    pub(super) fn open(&mut self, queue: u8) -> Result<u16> {
        let state = self.queue(queue)?;
        // A step of 0x40, 0x80 or 0xc0 from where it stood would wedge the
        // scheduler.
        let start = u8::from(state.write != 0 && state.write & 0x3f == 0);
        state.read = start;
        state.write = start;
        state.on = true;
        self.card.advance(queue.into(), start.into())?;
        Ok(start.into())
    }

    /// `iwl_trans_txq_disable`: what it still held will never be sent.
    pub(super) fn close(&mut self, queue: u8) -> Result<()> {
        let state = self.queue(queue)?;
        state.on = false;
        state.read = state.write;
        let left: Vec<Slot> = state.slots.iter_mut().filter_map(Option::take).collect();
        self.free.extend(left.into_iter().map(|slot| slot.buffer));
        Ok(())
    }

    pub(super) fn is_open(&mut self, queue: u8) -> bool {
        self.queue(queue).is_ok_and(|queue| queue.on)
    }

    /// Whether `queue` still holds frames.
    pub(super) fn busy(&mut self, queue: u8) -> bool {
        self.queue(queue).is_ok_and(|queue| queue.waiting() != 0)
    }

    /// The queues that hold frames, and how many each.
    pub(super) fn waiting(&self) -> Vec<(u8, u8)> {
        self.memory
            .iter()
            .flat_map(|memory| &memory.queues)
            .map(|(number, queue)| (*number, queue.waiting()))
            .filter(|&(_, waiting)| waiting != 0)
            .collect()
    }

    /// Whether another frame fits `queue`.
    pub(super) fn room(&mut self, queue: u8) -> bool {
        !self.free.is_empty()
            && self
                .queue(queue)
                .is_ok_and(|queue| queue.on && queue.waiting() < QUEUE_LIMIT)
    }

    /// The place in the ring, and so the sequence number's low byte, of the
    /// next frame on `queue`.
    pub(super) fn place(&mut self, queue: u8) -> Result<u8> {
        Ok(self.queue(queue)?.write)
    }

    /// `iwl_trans_pcie_tx`. [`Self::room`] said that it fits.
    pub(super) fn transmit(
        &mut self,
        queue: u8,
        frame: &Transmission<'_>,
        report: Option<u8>,
    ) -> Result<()> {
        let at = self.place(queue)?;
        let sequence = u16::from_le_bytes([at, queue]);
        let body = &frame.frame[frame.header..];
        let head = wire::TX_HEADER + frame.header.next_multiple_of(4);
        if head + body.len() > FRAME_BYTES {
            return Err(format!("a frame of {} bytes", frame.frame.len()));
        }
        let buffer = self
            .free
            .pop()
            .ok_or_else(|| String::from("no frame buffer"))?;
        let chunk = &self.memory()?.frames[usize::from(buffer) / FRAMES_PER_CHUNK];
        let offset = (usize::from(buffer) % FRAMES_PER_CHUNK) * FRAME_BYTES;
        let address = chunk.region().address + offset as u64;
        let command = frame.encode(sequence, address);
        // SAFETY: a buffer on the free list is the host's alone.
        unsafe {
            chunk.write_owned(offset, &command).map_err(dma)?;
            chunk
                .write_owned(offset + command.len(), body)
                .map_err(dma)?;
        }
        let mut pieces = alloc::vec![
            (address, FIRST_BYTES),
            (address + FIRST_BYTES as u64, command.len() - FIRST_BYTES),
        ];
        if !body.is_empty() {
            pieces.push((address + command.len() as u64, body.len()));
        }
        self.count(queue, at, frame.byte_count())?;
        let state = self.queue(queue)?;
        // SAFETY: the card reads up to the write index, which excludes this.
        unsafe {
            state
                .ring
                .write_owned(usize::from(at) * DESCRIPTOR_BYTES, &descriptor(&pieces))
                .map_err(dma)?;
        }
        state.slots[usize::from(at)] = Some(Slot { buffer, report });
        state.write = at.wrapping_add(1);
        let write = state.write;
        self.card.advance(queue.into(), write.into())
    }
}

impl<Q: BootIo> Drop for Transport<Q> {
    fn drop(&mut self) {
        // The memory of a card that did not confirm its stop is never freed:
        // an exposed chunk that is not released stays reserved.
        if self.stop().is_ok()
            && let Some(mut memory) = self.memory.take()
        {
            for chunk in memory.chunks() {
                // SAFETY: the card stopped, and nothing else knows these.
                let _ = unsafe { chunk.release() };
            }
        }
    }
}
