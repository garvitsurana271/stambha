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
use super::xhci::{Controller, Device, Plan, STALL, Shared, SlotId};
use crate::{
    block::BlockError,
    bus::dma::{DmaAllocator, DmaBuffer},
    input::Input,
};
use alloc::{format, string::String, vec::Vec};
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
/// How many report-descriptor bytes one interface's negotiation line dumps
/// in full when it describes neither a keyboard nor a pointer: both of a
/// laptop's internal iBridge descriptors (782 and 634 bytes) fit in it.
const MAX_DUMPED_DESCRIPTOR_BYTES: usize = 1024;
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
    /// The interface's pointer is a Digitizers Touch Pad read by the touch
    /// frames assembly and a precision touchpad profile, which needs a profile
    /// the descriptor describes; otherwise the pointer is read as an absolute
    /// one the translator reports.
    touch_pad: bool,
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
    buffer: DmaBuffer,
    /// Bytes one interrupt transfer asks for: the longest input report.
    length: usize,
    /// The interrupt OUT endpoint and a buffer for the longest output
    /// report, when the interface has both.
    output: Option<(Endpoint, DmaBuffer)>,
    /// The queued TD, if one is out.
    queued: Option<u64>,
    /// Polls that found a queued transfer the controller reports not yet
    /// complete, so a TD that never completes is counted rather than only
    /// waited for: an endpoint whose device sends nothing leaves its TD out
    /// and the poll returns without a word.
    incomplete: u64,
    /// Transfers the controller completed with no payload. A transfer with
    /// nothing in it decodes to no report and leaves the decoded and rejected
    /// counts both at zero, so it reads like an endpoint that transfers nothing
    /// until this counts it.
    empty_completions: u64,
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
    /// What the interface negotiated to be read as, said once at its start.
    negotiation: String,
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
            let (reports, touch_pad) = report::parse_with_application(bytes)
                .map_err(|error| BlockError::Unsupported(error.message()))?;
            // A Touch Pad's pointer is read by the frames assembly and the
            // precision touchpad profile only where a profile exists; the
            // trackpad here describes fingers' X and Y with no Input Mode
            // feature, so its pointer is read as an absolute one instead of
            // being left to a profile that never arrives.
            let touch_pad =
                touch_pad.is_some() && crate::input::ptp::Profile::select(&descriptor).is_some();
            Ok((descriptor, reports, touch_pad))
        });
        let legacy = described
            .as_ref()
            .map(|(_, reports, _)| reports.clone())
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
                let (descriptor, touch_pad) = if chosen == REPORT_PROTOCOL {
                    let (descriptor, _, touch_pad) = described?;
                    (Some(descriptor), touch_pad)
                } else {
                    (None, false)
                };
                Negotiated {
                    chosen,
                    reports,
                    touch_pad,
                    descriptor,
                    report_descriptor: raw.unwrap_or_default(),
                }
            }
            None => {
                let (descriptor, reports, touch_pad) = described?;
                // SET_PROTOCOL is only defined for boot-subclass devices.
                // SET_IDLE is optional for an ordinary report interface.
                match control(idle).await {
                    Ok(_) | Err(BlockError::Device { status: STALL }) => {}
                    Err(error) => return Err(error),
                }
                Negotiated {
                    chosen: REPORT_PROTOCOL,
                    reports,
                    touch_pad,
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
            touch_pad,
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
        let describes = reports.keys.is_some() || reports.pointer.is_some();
        let mut negotiation = format!(
            "class {:02x} subclass {:02x} protocol {:02x}: read as the {} protocol, {} \
             report-descriptor bytes describing {} input bytes, interrupt endpoint {} \
             max-packet interval {}{}",
            interface.class,
            interface.subclass,
            interface.protocol,
            if chosen == REPORT_PROTOCOL {
                "report"
            } else {
                "boot"
            },
            report_descriptor.len(),
            descriptor
                .as_ref()
                .map_or(BOOT_REPORT_BYTES, Descriptor::input_bytes),
            usize::from(endpoint.max_packet & MAX_PACKET_SIZE),
            endpoint.interval,
            if describes {
                if touch_pad {
                    String::from(", a Digitizers Touch Pad's reports are its own")
                } else {
                    String::new()
                }
            } else {
                String::from(", describes neither a keyboard nor a pointer")
            }
        );
        // Only one report ID decodes as a keyboard: `Keys::report` is the first
        // keyboard item's ID and `translate.rs` compares each report's own ID
        // against it, so a keyboard that reports over several IDs decodes only
        // that one and the others are read as noise. Say which ID it is, for
        // the log to be read against the reports that arrive.
        let keyboard_report =
            reports
                .keys
                .as_ref()
                .map_or(String::new(), |keys| match keys.report {
                    Some(report) => format!(", the keyboard report is ID {report}"),
                    None => String::from(", the keyboard report has no ID"),
                });
        let _ = core::fmt::Write::write_fmt(&mut negotiation, format_args!("{keyboard_report}"));
        // The descriptor is dumped for every interface: one that describes
        // neither a keyboard nor a pointer says what it holds instead, and one
        // that does describes reports whose IDs decide what decodes, so both
        // need their bytes in the log to be read against the reports.
        let bytes: Vec<String> = report_descriptor
            .iter()
            .take(MAX_DUMPED_DESCRIPTOR_BYTES)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let truncated = report_descriptor.len() > MAX_DUMPED_DESCRIPTOR_BYTES;
        let _ = core::fmt::Write::write_fmt(
            &mut negotiation,
            format_args!(
                ", descriptor: {}{}",
                bytes.join(" "),
                if truncated { " …" } else { "" }
            ),
        );
        let buffer = dma.allocate(length, length.next_power_of_two())?;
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
            length,
            output,
            queued: None,
            incomplete: 0,
            empty_completions: 0,
            retry: None,
            translator: if touch_pad {
                Translator::new_touch_pad(descriptor, reports)
            } else {
                Translator::new(descriptor, reports)
            },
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
            negotiation,
        }))
    }

    /// Legacy keyboard/pointer service. Use `poll_hid` for the complete report
    /// stream; this adapter exposes only the native `Input` vocabulary.
    pub fn poll(&mut self) -> Vec<Input> {
        self.poll_hid().inputs
    }

    /// Service the owned interrupt-IN endpoint, bounded to 16 reports.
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
        for _ in 0..16 {
            let length = self.length;
            let trb = match self.queued {
                Some(trb) => trb,
                None => {
                    let submitted =
                        self.controller
                            .borrow_mut()
                            .device(self.id)
                            .and_then(|mut device| {
                                device.submit(self.endpoint.dci(), self.buffer.physical(), length)
                            });
                    match submitted {
                        Ok(trb) => {
                            self.queued = Some(trb);
                            trb
                        }
                        Err(error) => {
                            let cause = format!(
                                "a transfer could not be queued: {}",
                                super::xhci::explain(&error)
                            );
                            self.fault(error, cause);
                            break;
                        }
                    }
                }
            };
            let result = match self.controller.borrow_mut().device(self.id) {
                Ok(mut device) => device.completed(self.endpoint.dci(), trb, length),
                Err(error) => Some(Err(error)),
            };
            let Some(result) = result else {
                self.incomplete += 1;
                break;
            };
            match result {
                Ok(bytes) => {
                    self.queued = None;
                    self.retry = None;
                    // A transfer the controller completed with no payload
                    // decodes to nothing and leaves the decoded and rejected
                    // counts both at zero, which reads like an endpoint that
                    // transfers nothing. Counted so the log can say which.
                    if bytes == 0 {
                        self.empty_completions += 1;
                    }
                    let bytes = self.buffer.bytes()[..bytes].to_vec();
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
                        Translated::Boot => {
                            self.pending.hid.reports.push(ReceivedReport::Boot(bytes))
                        }
                    }
                    continue;
                }
                Err(error) => {
                    self.error.get_or_insert_with(|| error.clone());
                    self.invalidate_touch();
                    self.invalidate_receiver(receiver::Error::Transport);
                    let recovered =
                        self.controller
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
                        self.queued = None;
                    }
                    self.retry = Some(match self.retry {
                        None => Retry::first(now),
                        Some(retry) => retry.next(now),
                    });
                    // Only an endpoint that cannot be made ready again
                    // stops the interface: a transfer that keeps failing
                    // is tried again for as long as the device stays.
                    if let Err(recovery) = recovered {
                        let cause = format!(
                            "the endpoint could not be made ready again ({}) after {}",
                            super::xhci::explain(&recovery),
                            super::xhci::explain(&error)
                        );
                        self.fault(recovery, cause);
                    }
                    break;
                }
            }
        }
        self.receiver_progress();
        self.drain_pending()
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

    /// What the interface negotiated to be read as: its class, subclass and
    /// protocol, the protocol chosen for it, how many report-descriptor bytes
    /// and input bytes they describe, and its interrupt endpoint's size and
    /// interval, said once at its start for the log.
    pub fn negotiation(&self) -> &str {
        &self.negotiation
    }

    /// Keyboard reports holding usages the native keyboard cannot report.
    pub fn dropped(&self) -> u64 {
        self.translator.dropped()
    }

    /// Reports decoded since the interface started, for diagnostics.
    pub fn received(&self) -> u64 {
        self.translator.received()
    }

    /// Polls whose queued transfer the controller reported not yet complete,
    /// for diagnostics. A device that sends nothing leaves its TD out and every
    /// poll counts one of these without the log saying so.
    pub fn incomplete(&self) -> u64 {
        self.incomplete
    }

    /// Transfers the controller completed with no payload, for diagnostics.
    /// Each one decodes to no report and leaves the decoded and rejected counts
    /// both at zero, so this is what tells an endpoint that completes empty from
    /// one that never completes at all.
    pub fn empty_completions(&self) -> u64 {
        self.empty_completions
    }

    /// Reports the descriptor rejected since the interface started, for
    /// diagnostics.
    pub fn rejected(&self) -> u64 {
        self.translator.rejected()
    }

    /// Transfers answered with no descriptor to decode them against, for
    /// diagnostics; the decoded and rejected counts both stay at zero for every
    /// one, so this is what tells an interface that decodes nothing because it
    /// has nothing to decode against from one that transfers nothing.
    pub fn boot_reports(&self) -> u64 {
        self.translator.boot_reports()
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
