// SPDX-License-Identifier: GPL-2.0-or-later
// Linux HID reference: Copyright (c) 1999 Andreas Gal;
// 2000-2005 Vojtech Pavlik; 2005 Michael Haboustak for Concept2, Inc;
// 2006-2012 Jiri Kosina; 2007-2008 Oliver Neukum.
// Source identities and adaptation scope: NOTICE.
//! Native USB HID report transport and descriptor-checked input.
//!
//! The original report descriptor and every received report keep IDs,
//! collections, usages and values through `poll_hid`, including consumer keys,
//! gamepads, extra buttons and multitouch. No contact/axis semantics or receiver
//! identity is synthesized. Delimiter sets select their primary usage branch;
//! vendor protocols require explicit additional support. Existing `poll` exposes
//! the legacy keyboard/pointer input vocabulary and standard boot fallback for
//! boot-subclass interfaces.
//! EP0 controls use descriptor lengths and status-stage acknowledgements;
//! endpoint stop/restart shares the controller's DMA retirement permission.
mod control;
pub mod descriptor;
mod error;
pub mod events;
mod lifecycle;
pub mod receiver;
mod report;
mod touch;
pub mod translate;
mod usages;

pub use descriptor::{DecodeError, Descriptor, Frame, ReportType};
pub use error::{ParseError, ParseErrorKind, Reader, UsageError};
pub use touch::{TouchDiscard, TouchFrame, TouchPoll};
pub use translate::{Translated, Translator};

use super::descriptor::{
    DEVICE_TO_HOST, Endpoint, GET_DESCRIPTOR, Interface, RECIPIENT_INTERFACE, TYPE_CLASS, setup,
};
use super::xhci::{Controller, Device, MAX_TD, Plan, STALL, Shared, SlotId};
use crate::{
    block::BlockError,
    bus::dma::{DmaAllocator, DmaBuffer},
    input::Input,
};
use alloc::{collections::VecDeque, format, string::String, vec::Vec};
use report::{Keys, Pointer, Reports};

pub const CLASS: u8 = 3;
const BOOT: u8 = 1;
const KEYBOARD: u8 = 1;
const MOUSE: u8 = 2;
const GET_REPORT: u8 = 0x01;
const SET_REPORT: u8 = 0x09;
const SET_IDLE: u8 = 0x0a;
const MAX_DESCRIPTOR_BYTES: usize = 4096;
const SET_PROTOCOL: u8 = 0x0b;
const HID_DESCRIPTOR: u8 = 0x21;
const REPORT_DESCRIPTOR: u8 = 0x22;
/// Boot reports fit eight bytes (HID 1.11 Appendix B); Linux `usbmouse`
/// caps its transfer there.
const BOOT_REPORT_BYTES: usize = 8;
/// An interrupt endpoint's wMaxPacketSize payload bits.
const MAX_PACKET_SIZE: u16 = 0x7ff;
/// Linux `hid_io_error`: retry after 13 ms, doubling to at least 100 ms,
/// for a second of failures; a failure half a second or more after that
/// second is a new error with a second of its own.
const FIRST_RETRY_MS: u64 = 13;
const LONGEST_RETRY_MS: u64 = 100;
const RETRY_WINDOW_US: u64 = 1_000_000;
const NEW_ERROR_US: u64 = 500_000;
/// How far apart an endpoint that failed for the whole second is tried
/// again. Linux resets the device there (`usb_queue_reset_device`), which
/// rebinds every interface of it; this driver keeps the device's other
/// interfaces running and tries the failed endpoint again this often.
const SLOW_RETRY_MS: u64 = 1_000;
const MICROSECONDS_PER_MILLISECOND: u64 = 1_000;
pub(super) const LED_PAGE: u32 = 0x08;
/// Main item bit 1: a Variable field, one value per usage.
pub(super) const VARIABLE: u32 = 2;
/// LED-page usages by input LED code, as `hidinput_configure_usage` maps
/// them: Num Lock, Caps Lock, Scroll Lock, Compose, Kana, Stand-By, System
/// Suspend, Mute, Generic Indicator, Message Waiting, External Power.
pub(super) const LED_USAGES: [u16; 11] = [
    0x01, 0x02, 0x03, 0x04, 0x05, 0x27, 0x4c, 0x09, 0x4b, 0x19, 0x4d,
];
/// include/linux/usb.h USB_CTRL_SET_TIMEOUT, the `usb_interrupt_msg` bound
/// `usbhid_output_report` uses.
const OUTPUT_TIMEOUT_US: u64 = 5_000_000;
/// How many interrupt transfers an interface keeps queued. The endpoint
/// takes one report each service interval only while a transfer waits.
/// Linux queues its one URB again from the completion interrupt; here a poll
/// queues it, milliseconds later, so one transfer gave one report a poll.
/// Sixteen cover 16 ms of a 1 kHz mouse, more than a busy guest usually
/// leaves between polls, and stay few on an event ring that every device of
/// the controller shares.
const QUEUED_REPORTS: usize = 16;
/// The most reports one poll takes, as it runs under the host drivers' lock.
const REPORTS_PER_POLL: usize = 16;
const BOOT_PROTOCOL: u16 = 0;
const REPORT_PROTOCOL: u16 = 1;
/// The Keyboard/Keypad usages the native keyboard reports.
pub(super) const KEY_USAGES: core::ops::RangeInclusive<u32> = 0x04..=0xdd;
pub(super) const MODIFIER_USAGES: core::ops::RangeInclusive<u32> = 0xe0..=0xe7;

pub(super) fn plan(interface: &Interface) -> Result<Plan, &'static str> {
    let endpoint =
        interrupt(interface, true).ok_or("HID interface without an interrupt IN endpoint")?;
    Ok(Plan::Hid(endpoint, interrupt(interface, false)))
}

/// `usbhid_start`: the first interrupt endpoint in each direction.
fn interrupt(interface: &Interface, input: bool) -> Option<Endpoint> {
    interface
        .endpoints
        .iter()
        .copied()
        .find(|e| e.kind() == 3 && e.is_in() == input)
}

/// Fetch the exact descriptor named by this interface's HID descriptor.
async fn read_descriptor(
    interface: &Interface,
    control: &mut impl AsyncFnMut([u8; 8]) -> Result<Vec<u8>, BlockError>,
) -> Result<Vec<u8>, BlockError> {
    let length = descriptor_length(interface).map_err(BlockError::Unsupported)?;
    let request = setup(
        DEVICE_TO_HOST | RECIPIENT_INTERFACE,
        GET_DESCRIPTOR,
        u16::from(REPORT_DESCRIPTOR) << 8,
        u16::from(interface.number),
        length,
    );
    // Linux `hid_get_class_descriptor` asks up to four times while the
    // device refuses or answers short, as some do right after configuration.
    let mut result = Err(BlockError::Protocol("short USB HID report descriptor"));
    for _ in 0..DESCRIPTOR_TRIES {
        result = match control(request).await {
            Ok(bytes) if bytes.len() == usize::from(length) => return Ok(bytes),
            Ok(_) => Err(BlockError::Protocol("short USB HID report descriptor")),
            Err(error) => Err(error),
        };
    }
    result
}

/// How many times the report descriptor is asked for (Linux usbhid).
const DESCRIPTOR_TRIES: usize = 4;

fn descriptor_length(interface: &Interface) -> Result<u16, &'static str> {
    let descriptor = interface
        .extra
        .iter()
        .find(|d| d.get(1) == Some(&HID_DESCRIPTOR))
        .ok_or("HID interface without a HID descriptor")?;
    if descriptor.len() < 6
        || usize::from(descriptor[0]) != descriptor.len()
        || descriptor.len() != 6 + usize::from(descriptor[5]) * 3
    {
        return Err("malformed USB HID descriptor");
    }
    let mut reports = descriptor[6..]
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|entry| entry[0] == REPORT_DESCRIPTOR);
    let entry = reports
        .next()
        .ok_or("HID interface without a report descriptor")?;
    if reports.next().is_some() {
        return Err("multiple HID report descriptors on one interface");
    }
    let length = u16::from_le_bytes([entry[1], entry[2]]);
    if length == 0 || usize::from(length) > MAX_DESCRIPTOR_BYTES {
        return Err("USB HID report descriptor length outside 1..4096");
    }
    Ok(length)
}

/// Why an interface is left unused.
pub const NO_REPORTS: &str = "HID interface without an input report";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
    /// A transport/cancellation failed. Keep the TD and DMA until the shared
    /// controller can acknowledge retirement.
    Faulted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReceivedReport {
    Data(Frame),
    /// A standard boot-protocol report; the original descriptor could not be
    /// used. `Poll::inputs` carries the Appendix B keyboard/mouse events.
    Boot(Vec<u8>),
    Rejected {
        bytes: Vec<u8>,
        error: DecodeError,
    },
}

/// One bounded service pass: native compatibility inputs and every received
/// descriptor-checked HID report. Frontends must consume `reports` to expose
/// consumer controls, extra buttons, gamepads and touch to the guest.
#[derive(Debug, Default)]
pub struct Poll {
    pub inputs: Vec<Input>,
    pub events: Vec<events::Event>,
    pub reports: Vec<ReceivedReport>,
}

/// The protocol and layout to read a boot interface with: its report
/// descriptor's, in the report protocol, when that is `usable` (describes
/// the keyboard or pointer the interface is), else `boot` in the boot
/// protocol.
fn boot_interface(
    described: Result<Reports, BlockError>,
    boot: Reports,
    usable: impl Fn(&Reports) -> bool,
) -> (u16, Reports) {
    match described {
        Ok(reports) if usable(&reports) => (REPORT_PROTOCOL, reports),
        _ => (BOOT_PROTOCOL, boot),
    }
}

/// How [`UsbInput::negotiate`] chose to read an interface.
pub(in crate::usb) struct Negotiated {
    chosen: u16,
    reports: Reports,
    descriptor: Option<Descriptor>,
    report_descriptor: Vec<u8>,
}

/// Failed transfers being retried, as Linux `hid_io_error` retries them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Retry {
    delay_ms: u64,
    /// When the next transfer may go out, and when the second of fast
    /// retries ends.
    at_us: u64,
    stop_us: u64,
    /// The endpoint failed for the whole second: it is tried again every
    /// [`SLOW_RETRY_MS`] until a report arrives.
    slow: bool,
}

impl Retry {
    fn first(now_us: u64) -> Self {
        Self {
            delay_ms: FIRST_RETRY_MS,
            at_us: now_us + FIRST_RETRY_MS * MICROSECONDS_PER_MILLISECOND,
            stop_us: now_us + RETRY_WINDOW_US,
            slow: false,
        }
    }

    /// The retry after another failure at `now_us`. A failure that comes
    /// [`NEW_ERROR_US`] or more after the second of retries ended is a new
    /// error, as an idle endpoint's rare failures are: it starts over. One
    /// that ends a second of failures makes the retries slow. Once slow, a
    /// failure that comes [`NEW_ERROR_US`] or more after the last retry went
    /// out is a new error too: that transfer waited without failing, so the
    /// endpoint worked again.
    fn next(self, now_us: u64) -> Self {
        let quiet_since = if self.slow { self.at_us } else { self.stop_us };
        if now_us > quiet_since + NEW_ERROR_US {
            return Self::first(now_us);
        }
        if self.slow || now_us > self.stop_us {
            return Self {
                delay_ms: SLOW_RETRY_MS,
                at_us: now_us + SLOW_RETRY_MS * MICROSECONDS_PER_MILLISECOND,
                slow: true,
                ..self
            };
        }
        let delay_ms = match self.delay_ms < LONGEST_RETRY_MS {
            true => self.delay_ms * 2,
            false => self.delay_ms,
        };
        Self {
            delay_ms,
            at_us: now_us + delay_ms * MICROSECONDS_PER_MILLISECOND,
            ..self
        }
    }
}

/// The bytes one interrupt transfer asks for to receive a report of
/// `report` bytes: whole packets of the endpoint's `max_packet`. A device
/// whose report is longer than its descriptor says then ends the transfer
/// with a short or a last whole packet, where a transfer of the described
/// length ends in a babble error that halts the endpoint; the bytes past the
/// described length are not read (Linux `hid_report_raw_event`).
fn whole_packets(report: usize, max_packet: u16) -> usize {
    match usize::from(max_packet & MAX_PACKET_SIZE) {
        0 => report,
        packet => report.div_ceil(packet) * packet,
    }
}

/// A buffer of report slots `length` bytes long, as its buffer, the bytes
/// from one slot to the next and the slots' number: [`QUEUED_REPORTS`], fewer
/// where they would not fit in 64 KiB, which no transfer may cross, or where
/// DMA memory is short, down to one.
fn report_slots(
    dma: &mut dyn DmaAllocator,
    length: usize,
) -> Result<(DmaBuffer, usize, usize), BlockError> {
    let stride = length.next_power_of_two();
    let mut slots = QUEUED_REPORTS;
    while slots > 1 {
        let bytes = stride * slots;
        if bytes <= MAX_TD {
            match dma.allocate(bytes, bytes) {
                Err(BlockError::NoDmaMemory) => {}
                allocated => return Ok((allocated?, stride, slots)),
            }
        }
        slots /= 2;
    }
    Ok((dma.allocate(length, stride)?, stride, 1))
}

/// A queued interrupt transfer and the report slot it fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Queued {
    trb: u64,
    slot: usize,
}

/// One HID interface the host polls.
pub struct UsbInput {
    controller: Shared,
    id: SlotId,
    interface: u8,
    report_descriptor: Vec<u8>,
    state: State,
    /// The original first transport failure, never replaced by a later error.
    error: Option<BlockError>,
    endpoint: Endpoint,
    /// `slots` report slots, `stride` bytes apart ([`report_slots`]).
    buffer: DmaBuffer,
    stride: usize,
    slots: usize,
    /// The slot the next transfer fills. Transfers complete in the order
    /// they were queued, so the slots are used in turn.
    next_slot: usize,
    /// Bytes one interrupt transfer asks for: the longest input report.
    length: usize,
    /// The interrupt OUT endpoint and a buffer for the longest output
    /// report, when the interface has both.
    output: Option<(Endpoint, DmaBuffer)>,
    /// The TDs that are out, in the order they were queued. The controller
    /// owns their slots until each completes or their cancellation is
    /// acknowledged, which ends all of them.
    queued: VecDeque<Queued>,
    /// Reports received so far, for diagnostics.
    received: u64,
    /// Transfer errors being retried.
    retry: Option<Retry>,
    translator: Translator,
    /// Completed output stays with this owner across later controller calls.
    pending: TouchPoll,
    touch: Option<touch::Assembler>,
    receiver: Option<receiver::Link>,
    /// Polling stopped for good: the device left, or its endpoint could
    /// not be made ready again.
    failed: bool,
    /// The first transfer failure was handed to the log.
    error_reported: bool,
    /// Why polling stopped for good.
    stop_cause: Option<String>,
    pub name: String,
}

impl UsbInput {
    pub(super) fn new(
        controller: Shared,
        device: &Device,
        interface: &Interface,
        endpoint: Endpoint,
        dma: &mut dyn DmaAllocator,
    ) -> Result<Option<Self>, BlockError> {
        let negotiated = {
            let mut c = controller.borrow_mut();
            stela_driver_base::stepped::block_on(Self::negotiate(interface, async |request| {
                c.device(device.id)?.control(request, &[])
            }))?
        };
        Self::start(controller, device, interface, endpoint, negotiated, dma)
    }

    /// The class requests that choose how an interface is read, each a
    /// control transfer `control` makes: its report descriptor, then
    /// SET_PROTOCOL for a boot interface and SET_IDLE.
    pub(in crate::usb) async fn negotiate(
        interface: &Interface,
        mut control: impl AsyncFnMut([u8; 8]) -> Result<Vec<u8>, BlockError>,
    ) -> Result<Negotiated, BlockError> {
        let index = u16::from(interface.number);
        // SET_IDLE reports on change only; a device may refuse.
        let idle = setup(TYPE_CLASS | RECIPIENT_INTERFACE, SET_IDLE, 0, index, 0);
        // The generic layout is authoritative for all report kinds. Boot
        // fallback is allowed only for a boot subclass interface.
        let raw = read_descriptor(interface, &mut control).await;
        let described = raw.as_ref().map_err(Clone::clone).and_then(|bytes| {
            let descriptor = Descriptor::parse(bytes)
                .map_err(|error| BlockError::Unsupported(error.message()))?;
            let reports =
                report::parse(bytes).map_err(|error| BlockError::Unsupported(error.message()))?;
            Ok((descriptor, reports))
        });
        let legacy = described
            .as_ref()
            .map(|(_, reports)| reports.clone())
            .map_err(Clone::clone);
        let boot = match (interface.subclass, interface.protocol) {
            (BOOT, KEYBOARD) => Some(boot_interface(
                legacy.clone(),
                Reports {
                    keys: Some(Keys::boot()),
                    pointer: None,
                    input_bytes: BOOT_REPORT_BYTES,
                },
                |reports| reports.keys.is_some(),
            )),
            (BOOT, MOUSE) => Some(boot_interface(
                legacy.clone(),
                Reports {
                    keys: None,
                    pointer: Some(Pointer::boot()),
                    input_bytes: BOOT_REPORT_BYTES,
                },
                |reports| reports.pointer.is_some(),
            )),
            _ => None,
        };
        let negotiated = match boot {
            Some((chosen, reports)) => {
                let request = setup(
                    TYPE_CLASS | RECIPIENT_INTERFACE,
                    SET_PROTOCOL,
                    chosen,
                    index,
                    0,
                );
                // Linux usbhid sends no SET_PROTOCOL: report protocol is the
                // default after reset, so a device refusing to confirm it
                // still works. Boot fallback depends on the switch.
                match control(request).await {
                    Ok(_) => {}
                    Err(BlockError::Device { status: STALL }) if chosen == REPORT_PROTOCOL => {}
                    Err(error) => return Err(error),
                }
                match control(idle).await {
                    Ok(_) | Err(BlockError::Device { status: STALL }) => {}
                    Err(error) => return Err(error),
                }
                let descriptor = if chosen == REPORT_PROTOCOL {
                    Some(described?.0)
                } else {
                    None
                };
                Negotiated {
                    chosen,
                    reports,
                    descriptor,
                    report_descriptor: raw.unwrap_or_default(),
                }
            }
            None => {
                let (descriptor, reports) = described?;
                // SET_PROTOCOL is only defined for boot-subclass devices.
                // SET_IDLE is optional for an ordinary report interface.
                match control(idle).await {
                    Ok(_) | Err(BlockError::Device { status: STALL }) => {}
                    Err(error) => return Err(error),
                }
                Negotiated {
                    chosen: REPORT_PROTOCOL,
                    reports,
                    descriptor: Some(descriptor),
                    report_descriptor: raw?,
                }
            }
        };
        Ok(negotiated)
    }

    /// The input owner [`Self::negotiate`] chose, with its transfer buffers.
    pub(in crate::usb) fn start(
        controller: Shared,
        device: &Device,
        interface: &Interface,
        endpoint: Endpoint,
        negotiated: Negotiated,
        dma: &mut dyn DmaAllocator,
    ) -> Result<Option<Self>, BlockError> {
        let Negotiated {
            chosen,
            reports,
            descriptor,
            report_descriptor,
        } = negotiated;
        if chosen == REPORT_PROTOCOL && descriptor.as_ref().is_none_or(|d| d.input_bytes() == 0) {
            return Ok(None);
        }
        if let Some(pointer) = &reports.pointer
            && pointer.x.map(|f| f.relative) != pointer.y.map(|f| f.relative)
        {
            return Err(BlockError::Unsupported(
                "HID pointer with one absolute and one relative axis",
            ));
        }
        let length = match chosen {
            REPORT_PROTOCOL => whole_packets(
                descriptor.as_ref().unwrap().input_bytes(),
                endpoint.max_packet,
            ),
            _ => usize::from(endpoint.max_packet & MAX_PACKET_SIZE).min(BOOT_REPORT_BYTES),
        };
        if length == 0 {
            return Err(BlockError::Unsupported("HID input report without data"));
        }
        let (buffer, stride, slots) = report_slots(dma, length)?;
        let longest = descriptor.as_ref().map_or(0, |descriptor| {
            descriptor
                .reports
                .iter()
                .filter(|layout| layout.kind == ReportType::Output)
                .map(|layout| layout.wire_bytes())
                .max()
                .unwrap_or(0)
        });
        let output = match interrupt(interface, false) {
            Some(out) if longest != 0 => {
                Some((out, dma.allocate(longest, longest.next_power_of_two())?))
            }
            _ => None,
        };
        Ok(Some(Self {
            controller,
            id: device.id,
            interface: interface.number,
            report_descriptor,
            state: State::Running,
            error: None,
            endpoint,
            buffer,
            stride,
            slots,
            next_slot: 0,
            length,
            output,
            queued: VecDeque::with_capacity(slots),
            received: 0,
            retry: None,
            translator: Translator::new(descriptor, reports),
            pending: TouchPoll::default(),
            touch: None,
            receiver: None,
            failed: false,
            error_reported: false,
            stop_cause: None,
            name: format!(
                "{} ({} interface {})",
                device.name(),
                device.location,
                interface.number
            ),
        }))
    }

    /// Legacy keyboard/pointer service. Use `poll_hid` for the complete report
    /// stream; this adapter exposes only the native `Input` vocabulary.
    pub fn poll(&mut self) -> Vec<Input> {
        self.poll_hid().inputs
    }

    /// Service the owned interrupt-IN endpoint, bounded to
    /// [`REPORTS_PER_POLL`] reports.
    pub fn poll_hid(&mut self) -> Poll {
        self.poll_touch_hid().hid
    }

    /// Same HID service pass, with opt-in complete hybrid frames. Use
    /// this method to consume assembled output; `poll_hid` keeps raw output.
    pub fn poll_touch_hid(&mut self) -> TouchPoll {
        let gone = self.controller.borrow().validate_device_id(self.id).err();
        if let Some(error) = gone {
            self.invalidate_touch();
            // Linux input_disconnect_device: a device that went away, as
            // behind a KVM switch, releases what it held, once.
            if self.state == State::Running {
                let (releases, events) = self.translator.release();
                self.pending.hid.inputs.extend(releases);
                self.pending.hid.events.extend(events);
                let cause = format!(
                    "the device left its port or was reset ({})",
                    super::xhci::explain(&error)
                );
                self.fault(error, cause);
            }
        }
        let now = self.controller.borrow().clock.now_us();
        if self.state != State::Running || self.retry.is_some_and(|retry| now < retry.at_us) {
            return self.drain_pending();
        }
        let mut taken = 0;
        while let Some(more) = self.take_reports(now, &mut taken) {
            // Queued again only now: a refused transfer behind a failed one
            // is no fault of its own, and the reports before it are taken.
            let idle = self.queued.is_empty();
            if !self.queue_reports() || taken >= REPORTS_PER_POLL || !(more || idle) {
                break;
            }
        }
        self.receiver_progress();
        self.drain_pending()
    }

    /// Take the reports that arrived, oldest first, until `taken` reaches
    /// [`REPORTS_PER_POLL`]: whether there were any, or `None` once a
    /// transfer failed, after the reports before it were taken.
    fn take_reports(&mut self, now: u64, taken: &mut usize) -> Option<bool> {
        let before = *taken;
        while *taken < REPORTS_PER_POLL
            && let Some(&Queued { trb, slot }) = self.queued.front()
        {
            let result = match self.controller.borrow_mut().device(self.id) {
                Ok(mut device) => device.completed(self.endpoint.dci(), trb, self.length),
                Err(error) => Some(Err(error)),
            };
            match result {
                None => break,
                Some(Ok(bytes)) => {
                    self.queued.pop_front();
                    self.retry = None;
                    self.received += 1;
                    *taken += 1;
                    let at = slot * self.stride;
                    let bytes = self.buffer.bytes()[at..at + bytes].to_vec();
                    self.report(bytes);
                }
                Some(Err(error)) => {
                    self.recover(error, now);
                    return None;
                }
            }
        }
        Some(*taken != before)
    }

    /// Queue a transfer for every free report slot; whether the endpoint has
    /// one queued. The controller refuses more once a queued transfer failed:
    /// that one's completion then says why, so a refusal stops the interface
    /// only when none is out.
    fn queue_reports(&mut self) -> bool {
        while self.queued.len() < self.slots {
            let slot = self.next_slot;
            let physical = self.buffer.physical() + (slot * self.stride) as u64;
            let submitted = self
                .controller
                .borrow_mut()
                .device(self.id)
                .and_then(|mut device| device.submit(self.endpoint.dci(), physical, self.length));
            match submitted {
                Ok(trb) => {
                    self.queued.push_back(Queued { trb, slot });
                    self.next_slot = (slot + 1) % self.slots;
                }
                Err(_) if !self.queued.is_empty() => break,
                Err(error) => {
                    let cause = format!(
                        "a transfer could not be queued: {}",
                        super::xhci::explain(&error)
                    );
                    self.fault(error, cause);
                    return false;
                }
            }
        }
        true
    }

    /// Translate one received report into the pending output.
    fn report(&mut self, bytes: Vec<u8>) {
        let events_at = self.pending.hid.events.len();
        let translated = self.translator.translate(
            &bytes,
            &mut self.pending.hid.events,
            &mut self.pending.hid.inputs,
        );
        match translated {
            Translated::Data(frame) => {
                if let Some(assembly) = &mut self.touch {
                    for event in &self.pending.hid.events[events_at..] {
                        if let events::Event::Touch(packet) = event {
                            assembly.update(
                                &frame,
                                packet,
                                &mut self.pending.frames,
                                &mut self.pending.discarded,
                            );
                        }
                    }
                }
                self.pending.hid.reports.push(ReceivedReport::Data(frame));
                self.receiver_observe(&bytes);
            }
            Translated::Rejected(error) => {
                self.pending
                    .hid
                    .reports
                    .push(ReceivedReport::Rejected { bytes, error });
                self.invalidate_touch();
                self.invalidate_receiver(receiver::Error::RejectedReport);
            }
            Translated::Boot => self.pending.hid.reports.push(ReceivedReport::Boot(bytes)),
        }
    }

    /// Make the endpoint ready again after a transfer failed with `error`,
    /// and wait before the next one. The acknowledged reset or clear ends
    /// every queued transfer; without it the controller may still write
    /// their slots, so they stay queued.
    fn recover(&mut self, error: BlockError, now: u64) {
        self.error.get_or_insert_with(|| error.clone());
        self.invalidate_touch();
        self.invalidate_receiver(receiver::Error::Transport);
        let recovered = self
            .controller
            .borrow_mut()
            .device(self.id)
            .and_then(|mut device| {
                if error == (BlockError::Device { status: STALL }) {
                    device.clear(&self.endpoint)
                } else {
                    device.reset_endpoint(&self.endpoint)
                }
            });
        if recovered.is_ok() {
            self.queued.clear();
        }
        self.retry = Some(match self.retry {
            None => Retry::first(now),
            Some(retry) => retry.next(now),
        });
        // Only an endpoint that cannot be made ready again stops the
        // interface: a transfer that keeps failing is tried again for as
        // long as the device stays.
        if let Err(recovery) = recovered {
            let cause = format!(
                "the endpoint could not be made ready again ({}) after {}",
                super::xhci::explain(&recovery),
                super::xhci::explain(&error)
            );
            self.fault(recovery, cause);
        }
    }

    /// Take completed output without hardware access. After an interrupted
    /// service pass this preserves its prefix; it does not cancel a transfer,
    /// reset the endpoint or grant DMA retirement/retry permission.
    pub fn drain_pending(&mut self) -> TouchPoll {
        core::mem::take(&mut self.pending)
    }

    /// Stop polling for good with `error`; `cause` says why in the log's
    /// words, and the first cause stays.
    fn fault(&mut self, error: BlockError, cause: String) {
        self.error.get_or_insert(error);
        self.stop_cause.get_or_insert(cause);
        self.failed = true;
        self.state = State::Faulted;
        self.invalidate_touch();
        self.invalidate_receiver(receiver::Error::Transport);
    }

    /// The last report received, as it arrived, for diagnostics.
    pub fn last_report(&self) -> &[u8] {
        self.translator.last_report()
    }

    /// Reports received since the interface started, for diagnostics.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// Keyboard reports holding usages the native keyboard cannot report.
    pub fn dropped(&self) -> u64 {
        self.translator.dropped()
    }

    /// Whether polling stopped for good: the device left, or its endpoint
    /// could not be made ready again after a failure.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Why polling stopped for good, once it has.
    pub fn stop_cause(&self) -> Option<&str> {
        self.stop_cause.as_deref()
    }

    /// The first transfer failure, the first time it is asked for after it
    /// happened: the log's one line for an interface that is retried.
    pub fn take_first_error(&mut self) -> Option<BlockError> {
        if self.error_reported {
            return None;
        }
        let error = self.error.clone()?;
        self.error_reported = true;
        Some(error)
    }

    /// Whether the endpoint failed for a whole second of retries and is now
    /// tried again once a second.
    pub fn retrying_slowly(&self) -> bool {
        self.retry.is_some_and(|retry| retry.slow)
    }
}

#[cfg(test)]
mod tests;
