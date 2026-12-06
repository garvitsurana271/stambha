// SPDX-License-Identifier: GPL-2.0-or-later
// Apple iPhone USB tethering, the interface Linux `ipheth` drives.
//!
//! The phone exposes a vendor-specific interface (class 0xff, subclass 0xfd,
//! protocol 1) whose nonzero alternate setting carries one bulk IN and one
//! bulk OUT endpoint. Attach reads the station address with vendor request
//! 0x00, asks the phone for NCM receive framing with request 0x04, and then
//! selects the bulk alternate setting (SET_INTERFACE). The carrier is vendor
//! request 0x45: the phone reports it only after it has exchanged a transfer
//! with the host (`confirmed_pairing` in `drivers/net/usb/ipheth.c`), so a
//! completed bulk IN transfer, even an empty one, precedes the carrier check.
//!
//! RX is either legacy framing (two bytes of padding then one Ethernet frame)
//! or CDC NCM transfer blocks (an NTH16 header directly followed by the
//! phone's fixed-size NDP16 header and up to 22 datagram entries). TX is
//! always a bare Ethernet frame without padding, as macOS sends it. The phone
//! enables the link only after the user trusts the computer; this driver does
//! not pair, so the host must have been trusted by the phone already. The
//! state line (`Link::diagnostic`) says that when no transfer has arrived.
//!
//! Evidence: Linux `drivers/net/usb/ipheth.c` (probe, `ipheth_get_macaddr`,
//! `ipheth_enable_ncm`, `ipheth_carrier_set`, `ipheth_rcvbulk_callback_legacy`
//! and `_ncm`, `ipheth_tx`) and the CDC NCM 1.0 structures it uses.
use super::descriptor::{Endpoint, Interface, RECIPIENT_INTERFACE, SET_INTERFACE, setup};
use super::xhci::{Device, Operation, Plan, Shared, SlotId, TransferTicket};
use crate::{
    Deadline,
    block::BlockError,
    bus::dma::{DmaAllocator, DmaBuffer},
    net::{Link, LinkError, MAX_FRAME, Mac},
};
use alloc::{collections::VecDeque, format, string::String, vec, vec::Vec};

/// Apple's USB vendor ID.
pub const VENDOR: u16 = 0x05ac;
/// The tethering interface's class, subclass and protocol.
pub const CLASS: u8 = 0xff;
pub const SUBCLASS: u8 = 0xfd;
pub const PROTOCOL: u8 = 1;

/// Vendor requests and their answer layout (Linux `IPHETH_CMD_*`).
const GET_MACADDR: u8 = 0x00;
const ENABLE_NCM: u8 = 0x04;
const CARRIER: u8 = 0x45;
const CARRIER_ON: u8 = 0x04;
const CONTROL_LENGTH: u16 = 0x40;
/// The legacy receive buffer begins with two bytes of padding.
const IP_ALIGN: usize = 2;
const LEGACY_RX_BYTES: usize = IP_ALIGN + MAX_FRAME;
/// The phone caps an NCM receive block at 64 KiB.
const NCM_RX_BYTES: usize = 64 * 1024;
/// NTH16 (12 bytes) plus the fixed NDP16 (96 bytes) iOS always sends.
const NTH16_SIZE: usize = 12;
const NDP16_MAX_DPE: usize = 22;
const NDP16_DPE_OFFSET: usize = NTH16_SIZE + 8;
const NCM_HEADER: usize = NTH16_SIZE + 8 + NDP16_MAX_DPE * 4;
const NTH16_SIGN: u32 = u32::from_le_bytes(*b"NCMH");
const NDP16_SIGN: u32 = u32::from_le_bytes(*b"NCM0");
/// How long one OUT transfer may stay outstanding before it is cancelled.
const SEND_US: u64 = 1_000_000;
/// How often the carrier is asked; Linux polls once a second.
const CARRIER_US: u64 = 1_000_000;
/// xHCI's Incompatible Device Error, which only retiring the slot ends.
const INCOMPATIBLE_DEVICE: u32 = 22;

/// How the phone frames received Ethernet traffic.
#[derive(Clone, Copy, Debug)]
enum Framing {
    Legacy,
    Ncm,
}

/// The interfaces and endpoints one phone uses.
#[derive(Clone, Debug)]
pub struct Binding {
    interface: u8,
    alternate: u8,
    input: Endpoint,
    output: Endpoint,
}

impl Binding {
    /// The interface setting this binding selects.
    pub(super) fn setting(&self) -> (u8, u8) {
        (self.interface, self.alternate)
    }

    pub(super) fn endpoints(&self) -> Vec<Endpoint> {
        vec![self.input, self.output]
    }
}

fn is_tethering(interface: &Interface) -> bool {
    (interface.class, interface.subclass, interface.protocol) == (CLASS, SUBCLASS, PROTOCOL)
}

/// The alternate setting of `interface` that carries its bulk pair, if any.
fn bulk_setting<'a>(interface: &Interface, all: &'a [Interface]) -> Option<&'a Interface> {
    all.iter().find(|setting| {
        setting.number == interface.number
            && setting.alternate != interface.alternate
            && is_tethering(setting)
            && setting.endpoints.iter().any(|e| e.kind() == 2 && e.is_in())
            && setting
                .endpoints
                .iter()
                .any(|e| e.kind() == 2 && !e.is_in())
    })
}

/// The configurations, in order, whose tethering interface this driver
/// can take. Selection prefers them over the generic supported-function
/// score so the phone's tethering configuration, not its image-transfer
/// one, is chosen; the first that also survives sanitization and plans is
/// the one taken.
pub(super) fn configurations(device: &Device) -> Vec<usize> {
    if !device.offers_tethering() {
        return Vec::new();
    }
    device
        .configurations
        .iter()
        .enumerate()
        .filter(|(_, configuration)| {
            let all = super::descriptor::interfaces(configuration);
            all.iter()
                .filter(|interface| interface.alternate == 0)
                .any(|interface| is_tethering(interface) && bulk_setting(interface, &all).is_some())
        })
        .map(|(index, _)| index)
        .collect()
}

pub(super) fn plan(
    device: &Device,
    interface: &Interface,
    all: &[Interface],
) -> Result<Plan, &'static str> {
    let vendor = u16::from_le_bytes([device.descriptor[8], device.descriptor[9]]);
    if vendor != VENDOR {
        return Err("not an Apple USB device");
    }
    if !is_tethering(interface) {
        return Err("not the iPhone tethering interface");
    }
    let setting = bulk_setting(interface, all)
        .ok_or("iPhone tethering interface without its bulk alternate setting")?;
    let input = setting
        .endpoints
        .iter()
        .copied()
        .find(|endpoint| endpoint.kind() == 2 && endpoint.is_in())
        .ok_or("iPhone tethering interface without a bulk IN endpoint")?;
    let output = setting
        .endpoints
        .iter()
        .copied()
        .find(|endpoint| endpoint.kind() == 2 && !endpoint.is_in())
        .ok_or("iPhone tethering interface without a bulk OUT endpoint")?;
    Ok(Plan::Iphone(Binding {
        interface: setting.number,
        alternate: setting.alternate,
        input,
        output,
    }))
}

/// The OUT transfer the controller still owns.
struct Sending {
    ticket: TransferTicket,
    bytes: usize,
    deadline: Deadline,
}

/// What an endpoint reset under way is for.
enum Reset {
    /// A failed IN transfer, dropped once its endpoint is reset.
    Input,
    /// A failed or timed-out OUT transfer, reported once it is cancelled.
    Output(BlockError),
}

pub struct UsbIphone {
    controller: Shared,
    id: SlotId,
    binding: Binding,
    framing: Framing,
    mac: Mac,
    receive: DmaBuffer,
    /// Received frames of a block not yet taken.
    pending: VecDeque<Vec<u8>>,
    send: DmaBuffer,
    queued: Option<TransferTicket>,
    sending: Option<Sending>,
    resetting: Option<(Operation, Reset)>,
    sent_error: Option<BlockError>,
    /// A bulk IN transfer has completed: the phone has opened the link.
    confirmed: bool,
    /// The carrier last reported by request 0x45.
    up: bool,
    next_carrier: Option<Deadline>,
    /// The carrier request under way, started without waiting and looked at
    /// again each service turn ([`UsbIphone::pump_carrier`]), so a phone
    /// that stops answering cannot hold the controller for the request's
    /// deadline.
    carrier_check: Option<Operation>,
    /// Carrier requests that failed. A failure keeps the last answer, as
    /// Linux `ipheth_carrier_set` does, and is counted for the state line.
    carrier_errors: u64,
    /// Transfers and frames dropped as damaged, as usbnet counts `rx_errors`.
    rx_dropped: u64,
    pub location: String,
}

fn link_error(error: BlockError) -> LinkError {
    LinkError::Adapter(format!("USB iPhone tethering: {error}"))
}

/// The carrier request's answer: the phone reports it in one byte, or in
/// the second of a longer reply, as `ipheth_carrier_set` reads it.
fn carrier_on(reply: &[u8]) -> bool {
    match reply {
        [on] => *on == CARRIER_ON,
        [_, on, ..] => *on == CARRIER_ON,
        _ => false,
    }
}

/// Split one completed IN transfer into the Ethernet frames it carries.
fn decode(bytes: &[u8], framing: Framing, dropped: &mut u64) -> Vec<Vec<u8>> {
    // The phone sends empty transfers periodically and a four-byte control
    // frame first; neither is a damaged frame.
    if bytes.is_empty() || (bytes.len() == 4 && bytes[0] == 0 && bytes[1] == 1) {
        return Vec::new();
    }
    match framing {
        Framing::Legacy => {
            if bytes.len() <= IP_ALIGN {
                *dropped = dropped.saturating_add(1);
                return Vec::new();
            }
            let frame = &bytes[IP_ALIGN..];
            if frame.len() > MAX_FRAME {
                *dropped = dropped.saturating_add(1);
                return Vec::new();
            }
            vec![frame.to_vec()]
        }
        Framing::Ncm => ncm_frames(bytes, dropped),
    }
}

/// The Ethernet frames of an NCM transfer block, as `ipheth_rcvbulk_callback_ncm`
/// reads the phone's fixed NTH16/NDP16 layout.
fn ncm_frames(bytes: &[u8], dropped: &mut u64) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    if bytes.len() < NCM_HEADER {
        *dropped = dropped.saturating_add(1);
        return frames;
    }
    let header = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let table = u16::from_le_bytes([bytes[10], bytes[11]]);
    let table_header = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if header != NTH16_SIGN || usize::from(table) != NTH16_SIZE || table_header != NDP16_SIGN {
        *dropped = dropped.saturating_add(1);
        return frames;
    }
    for entry in 0..NDP16_MAX_DPE {
        let at = NDP16_DPE_OFFSET + entry * 4;
        let index = usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
        let length = usize::from(u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]));
        // A null datagram pointer ends the table (CDC NCM 1.0 3.3.1).
        if index == 0 && length == 0 {
            return frames;
        }
        if index < NCM_HEADER || index >= bytes.len() || length > bytes.len() - index {
            // Earlier frames in this block were already consumed, as Linux
            // delivers them before failing the callback.
            *dropped = dropped.saturating_add(1);
            return frames;
        }
        if length == 0 {
            continue;
        }
        if length > MAX_FRAME {
            *dropped = dropped.saturating_add(1);
            continue;
        }
        frames.push(bytes[index..index + length].to_vec());
    }
    frames
}

impl UsbIphone {
    pub(super) fn new(
        controller: Shared,
        device: &Device,
        binding: Binding,
        dma: &mut dyn DmaAllocator,
    ) -> Result<Self, BlockError> {
        let control = u16::from(binding.interface);
        let (mac, framing) = {
            let mut host = controller.borrow_mut();
            let mut c = host.device(device.id)?;
            let request = setup(0xc0, GET_MACADDR, 0, control, CONTROL_LENGTH);
            let reply = c.control(request, &[])?;
            if reply.len() < 6 {
                return Err(BlockError::Unsupported(
                    "iPhone tethering without a station address",
                ));
            }
            let mut mac = Mac([0; 6]);
            mac.0.copy_from_slice(&reply[..6]);
            // A phone that names no usable unicast address still gets a link:
            // the guest sends from this address and the phone's DHCP server
            // does not care which one it is.
            if !mac.is_valid() {
                mac = Mac::random(device.location.as_bytes());
            }
            // The official Apple driver puts a phone in NCM mode; a phone
            // that still refuses stays in the legacy framing it booted with.
            let framing = match c.control(setup(0x41, ENABLE_NCM, 0, control, 0), &[]) {
                Ok(_) => Framing::Ncm,
                Err(_) => Framing::Legacy,
            };
            (mac, framing)
        };
        let (receive_bytes, receive_align) = match framing {
            Framing::Legacy => (LEGACY_RX_BYTES, 2048),
            Framing::Ncm => (NCM_RX_BYTES, NCM_RX_BYTES),
        };
        let receive = dma.allocate(receive_bytes, receive_align)?;
        let send_align = MAX_FRAME
            .checked_next_power_of_two()
            .ok_or(BlockError::NoDmaMemory)?;
        let send = dma.allocate(MAX_FRAME, send_align)?;
        // Activate the bulk setting only after every bounded allocation
        // succeeded, so a failed attach never changes the phone's setting.
        {
            let mut host = controller.borrow_mut();
            let mut c = host.device(device.id)?;
            if binding.alternate != 0 {
                let request = setup(
                    RECIPIENT_INTERFACE,
                    SET_INTERFACE,
                    u16::from(binding.alternate),
                    control,
                    0,
                );
                c.control(request, &[])?;
            }
        }
        Ok(Self {
            controller,
            id: device.id,
            binding,
            framing,
            mac,
            receive,
            pending: VecDeque::new(),
            send,
            queued: None,
            sending: None,
            resetting: None,
            sent_error: None,
            confirmed: false,
            up: false,
            next_carrier: None,
            carrier_check: None,
            carrier_errors: 0,
            rx_dropped: 0,
            location: format!("{} ({})", device.location, device.name()),
        })
    }

    /// One look at the endpoint reset under way: whether none runs any more.
    fn advance(&mut self) -> Result<bool, BlockError> {
        let Some((operation, _)) = &mut self.resetting else {
            return Ok(true);
        };
        let result = {
            let mut host = self.controller.borrow_mut();
            host.device(self.id)?.poll(operation)
        };
        let Some(result) = result else {
            return Ok(false);
        };
        let (_, reset) = self.resetting.take().unwrap();
        result?;
        match reset {
            Reset::Input => self.rx_dropped = self.rx_dropped.saturating_add(1),
            Reset::Output(error) => {
                self.sending = None;
                self.sent_error = Some(error);
            }
        }
        Ok(true)
    }

    /// Whether the send buffer is free, as `cdc::UsbNet::sent`.
    fn sent(&mut self) -> Result<bool, LinkError> {
        if let Some(error) = self.sent_error.take() {
            return Err(link_error(error));
        }
        let output = self.binding.output;
        let Some(sending) = &self.sending else {
            return Ok(true);
        };
        let mut host = self.controller.borrow_mut();
        let mut c = host.device(self.id).map_err(link_error)?;
        let (error, clear) = match c.completed_ticket(&sending.ticket) {
            Some(Ok(actual)) if actual != sending.bytes => {
                self.sending = None;
                return Err(LinkError::Adapter(String::from(
                    "short USB iPhone OUT transfer",
                )));
            }
            Some(Ok(_)) => {
                self.sending = None;
                return Ok(true);
            }
            Some(Err(
                error @ BlockError::Device {
                    status: INCOMPATIBLE_DEVICE,
                },
            )) => {
                self.sending = None;
                return Err(link_error(error));
            }
            Some(Err(error)) => (error, true),
            None if sending.deadline.passed() => (BlockError::Timeout, false),
            None => return Ok(false),
        };
        // A carrier request under way holds EP0, which the transfer's reset
        // needs: it waits, the transfer kept for one of the next turns.
        if self.carrier_check.is_some() {
            return Ok(false);
        }
        let operation = match clear {
            true => c.start_clear(&output),
            false => c.start_cancel(output.dci()),
        }
        .map_err(link_error)?;
        drop(host);
        self.resetting = Some((operation, Reset::Output(error)));
        self.advance().map_err(link_error)?;
        match self.sent_error.take() {
            Some(error) => Err(link_error(error)),
            None => Ok(false),
        }
    }

    /// Submit or complete one receive transfer, queueing every frame it
    /// carries. Any complete transfer, including an empty one, confirms the
    /// phone has opened the link.
    fn pump(&mut self) -> Result<(), LinkError> {
        if !self.advance().map_err(link_error)? {
            return Ok(());
        }
        if !self.pending.is_empty() {
            return Ok(());
        }
        let mut host = self.controller.borrow_mut();
        let mut c = host.device(self.id).map_err(link_error)?;
        let input = self.binding.input;
        let capacity = self.receive.len();
        if self.queued.is_none() {
            self.queued = Some(
                c.submit_ticket(input.dci(), self.receive.physical(), capacity)
                    .map_err(link_error)?,
            );
        }
        let Some(result) = c.completed_ticket(self.queued.as_ref().unwrap()) else {
            return Ok(());
        };
        // A carrier request under way holds EP0, which a failed transfer's
        // reset needs: the transfer stays queued with its error, read again
        // once the request has ended, and the turn after takes the reset.
        if result.is_err() && self.carrier_check.is_some() {
            return Ok(());
        }
        self.queued = None;
        let bytes = match result {
            Ok(bytes) => &self.receive.bytes()[..bytes],
            Err(_) => {
                let operation = c.start_clear(&input).map_err(link_error)?;
                drop(host);
                self.resetting = Some((operation, Reset::Input));
                self.advance().map_err(link_error)?;
                return Ok(());
            }
        };
        self.confirmed = true;
        let frames = decode(bytes, self.framing, &mut self.rx_dropped);
        for frame in frames {
            self.pending.push_back(frame);
        }
        Ok(())
    }

    /// Look at the carrier request under way, or start one. The request is
    /// started without waiting and polled each turn, so a phone that stops
    /// answering cannot hold the controller for the request's deadline:
    /// while it runs, the last carrier answer stands. EP0 takes one
    /// control transfer at a time, so the request waits for an endpoint
    /// reset under way, and a reset for the request
    /// ([`UsbIphone::pump`] and [`UsbIphone::sent`]).
    fn pump_carrier(&mut self) {
        if let Some(mut request) = self.carrier_check.take() {
            let mut host = self.controller.borrow_mut();
            // The phone left its port: its carrier is down.
            let Ok(mut c) = host.device(self.id) else {
                self.up = false;
                return;
            };
            match c.poll(&mut request) {
                // Still under way: looked at again next turn.
                None => self.carrier_check = Some(request),
                Some(Ok(reply)) => self.up = carrier_on(&reply),
                // A request that failed says nothing about the link: Linux
                // `ipheth_carrier_set` returns on a `usb_control_msg` error
                // without touching the carrier, and asks again next second.
                Some(Err(_)) => self.carrier_errors = self.carrier_errors.saturating_add(1),
            }
            return;
        }
        self.start_carrier();
    }

    /// Start the carrier request ([`UsbIphone::pump_carrier`]), when its
    /// second has passed, no endpoint reset runs and EP0 is free.
    fn start_carrier(&mut self) {
        if self.resetting.is_some() || self.next_carrier.is_some_and(|deadline| !deadline.passed())
        {
            return;
        }
        let control = u16::from(self.binding.interface);
        let mut host = self.controller.borrow_mut();
        let clock = host.clock;
        let Ok(mut c) = host.device(self.id) else {
            self.up = false;
            return;
        };
        let request = setup(0xc0, CARRIER, 0, control, CONTROL_LENGTH);
        let Ok(operation) = c.start_control(request, &[]) else {
            // Another control transfer holds EP0: tried again next turn,
            // without spending the carrier's second.
            return;
        };
        self.next_carrier = clock.try_deadline(CARRIER_US).ok();
        self.carrier_check = Some(operation);
    }
}

impl Link for UsbIphone {
    fn mac(&self) -> Mac {
        self.mac
    }

    /// Linux waits for a transfer before trusting the carrier: the phone
    /// shows the link only once it has opened the tethering data path.
    /// The carrier request runs one step a turn, never holding the
    /// controller while it waits.
    ///
    /// A transfer that failed is recovered and counted, never returned as
    /// a carrier change: [`Link::receive`] says a failed bus transfer is
    /// dropped and counted, and only request 0x45 reports the phone's link.
    /// A failed request keeps its last answer, as `ipheth_carrier_set`
    /// does, so one bad turn cannot bounce macOS's address off the link.
    fn carrier(&mut self) -> bool {
        let _ = self.pump();
        if !self.confirmed {
            return false;
        }
        self.pump_carrier();
        self.up
    }

    /// The phone's address is its own, read at attach, with no request
    /// that changes it: taking the guest's station address succeeds
    /// exactly when the guest already sends from this phone's address —
    /// what a failover back to a recovered phone asks for, the guest's
    /// address being the first adapter's — and any other address is
    /// refused, as a spare the phone cannot be.
    fn adopt_station(&mut self, mac: Mac) -> bool {
        self.mac == mac
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), LinkError> {
        let idle = self.advance().map_err(link_error)?;
        if frame.len() > MAX_FRAME {
            return Err(LinkError::Adapter(String::from(
                "frame above the Ethernet maximum",
            )));
        }
        if !idle || !self.sent()? {
            return Err(LinkError::Busy);
        }
        let mut host = self.controller.borrow_mut();
        let clock = host.clock;
        let mut c = host.device(self.id).map_err(link_error)?;
        c.endpoint_ready(self.binding.output.dci())
            .map_err(link_error)?;
        let deadline = clock
            .try_deadline(SEND_US)
            .map_err(|_| LinkError::Adapter(String::from("USB iPhone send clock unavailable")))?;
        // macOS sends the frame alone, without the legacy receive padding and
        // without a zero-length packet after an exact packet multiple, as
        // `ipheth_tx` does (`URB_ZERO_PACKET` stays clear).
        self.send.bytes_mut()[..frame.len()].copy_from_slice(frame);
        let output = self.binding.output;
        let ticket = c
            .submit_ticket(output.dci(), self.send.physical(), frame.len())
            .map_err(link_error)?;
        drop(host);
        self.sending = Some(Sending {
            ticket,
            bytes: frame.len(),
            deadline,
        });
        self.sent().map(|_| ())
    }

    fn receive(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        self.pump()?;
        Ok(self.pending.pop_front())
    }

    fn diagnostic(&mut self) -> Option<String> {
        let framing = match self.framing {
            Framing::Legacy => "legacy",
            Framing::Ncm => "NCM",
        };
        let mut line = format!(
            "usb iphone {framing}, carrier {}, {}, {} frames waiting, {} dropped",
            if self.up { "up" } else { "down" },
            if self.confirmed {
                "phone opened the link"
            } else {
                "waiting for the phone: unlock it, trust this computer and \
                 turn on Personal Hotspot (pairing with a new computer is not \
                 implemented)"
            },
            self.pending.len(),
            self.rx_dropped,
        );
        if self.carrier_errors > 0 {
            line.push_str(&format!(", {} carrier errors", self.carrier_errors));
        }
        Some(line)
    }
}

#[cfg(test)]
mod tests;
