//! Milestone 2: the guest's LE scan runs on the lent controller, and what
//! the controller hears reaches the guest.
//!
//! bluetoothd 26B123 scans with Apple's multi-core commands on this board
//! (`super::super::model`'s notes): Multi-core LE Set Scan Parameters
//! (0xFE37) sets each core's scan type, interval and window, and Multi-core
//! LE Set Scan Enable (0xFE29) starts or stops the cores it names. A host
//! controller knows neither, and no vendor command ever reaches it
//! ([`super::policy`]), so the shadow answers both, as it answers the
//! duplicate list wipe (0xFE2A) and the low-power core's statistics (0xFE3B),
//! and the bridge runs the scan they ask for with the standard commands
//! every LE controller has: LE Set Scan Parameters (0x200B) and LE Set Scan
//! Enable (0x200C) (Bluetooth Core v5.4 Vol 4 Part E 7.8.10-7.8.11). The
//! standard pair from the guest, which the module lists, is run the same
//! way.
//!
//! - A start runs the parameters of the lowest core it names that has
//!   them, as the controller has one scanner; bluetoothd's first scan names
//!   the main core (1) alone, its parameters passive, 300 ms interval and
//!   30 ms window. The controller is stopped first if it scans (its
//!   parameters cannot change while it does), then given the parameters,
//!   then started, with the guest's duplicate filter.
//! - The controller scans from its own public address and with no accept
//!   list, so it reports every advertiser and the host filters. The
//!   guest's random address reaches the controller too (milestone 3), for
//!   the connections the guest initiates from it: the shadow takes it only
//!   while the guest neither scans, advertises nor initiates, and the
//!   controller's scan, if it may still run, is stopped first.
//! - The guest gets the shadow's answer to its command once every step is
//!   answered. A step the controller refuses falls the bridge back to the
//!   model, as a forwarded command's error does, but for Command Disallowed
//!   to a stop, which a controller gives when it was not scanning.
//!
//! The controller's reports reach the guest as LE Advertising Reports
//! (LE Meta subevent 0x02, 7.7.65.2), the form a controller gives under the
//! LE event mask bluetoothd sets (0x1F: no extended reports), and only
//! while the guest's scan runs. An LE Extended Advertising Report (0x0D,
//! 7.7.65.13), which a controller sends only when its extended scan runs,
//! becomes one legacy report for each legacy advertising PDU it carries;
//! an extended PDU has no legacy form and is dropped. Whether bluetoothd's
//! multi-core scan consumes subevent 0x02 is UNVERIFIED: the 26B123
//! consumer was not traced.
use super::policy::{self, ChipCommand};
use alloc::{collections::VecDeque, vec, vec::Vec};

/// LE Set Scan Parameters and LE Set Scan Enable (7.8.10, 7.8.11).
pub const SET_SCAN_PARAMETERS: u16 = 0x200b;
pub const SET_SCAN_ENABLE: u16 = 0x200c;
/// LE Set Random Address (7.8.4).
pub const SET_RANDOM_ADDRESS: u16 = 0x2005;
/// Apple's multi-core scan parameters and enable.
const MULTI_CORE_PARAMETERS: u16 = 0xfe37;
const MULTI_CORE_ENABLE: u16 = 0xfe29;
/// The LE Meta event and its advertising report subevents (7.7.65).
const LE_META: u8 = 0x3e;
const ADVERTISING_REPORT: u8 = 0x02;
const DIRECTED_ADVERTISING_REPORT: u8 = 0x0b;
const EXTENDED_ADVERTISING_REPORT: u8 = 0x0d;
/// Command Disallowed (Vol 1 Part F 1.3).
pub const COMMAND_DISALLOWED: u8 = 0x0c;
/// The longest legacy advertising data (Vol 6 Part B 2.3.1).
const LEGACY_DATA: usize = 31;

/// Scan parameters, as LE Set Scan Parameters takes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parameters {
    /// Active scanning, which asks advertisers for their scan responses.
    pub active: bool,
    /// Interval and window, in 0.625 ms units.
    pub interval: u16,
    pub window: u16,
}

/// The specification's defaults (7.8.10): passive, 10 ms each.
const DEFAULT: Parameters = Parameters {
    active: false,
    interval: 0x0010,
    window: 0x0010,
};

/// A scan the controller runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Running {
    pub parameters: Parameters,
    /// Whether the controller filters duplicate reports.
    pub duplicates_filtered: bool,
}

impl Running {
    /// Interval and window in microseconds.
    pub fn interval_us(&self) -> u32 {
        u32::from(self.parameters.interval) * 625
    }

    pub fn window_us(&self) -> u32 {
        u32::from(self.parameters.window) * 625
    }
}

/// What the guest's command asks of the controller's scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Start(Running),
    Stop,
    /// LE Set Random Address (7.8.4), which the shadow took, so the
    /// guest's scan, advertising and initiating are off: the controller
    /// takes the address too, for the connections the guest initiates from
    /// it, its scan stopped first if it may still run.
    Address([u8; 6]),
}

/// The steps of a scan change: the controller's commands still to send,
/// the one in flight, and the scan a start runs.
#[derive(Debug, Clone)]
pub struct Steps {
    pub rest: VecDeque<ChipCommand>,
    pub current: Option<ChipCommand>,
    pub request: Request,
}

/// The guest's scan parameters and the controller's scan.
#[derive(Debug, Clone, Default)]
pub struct Scan {
    /// Each multi-core scan core's parameters: cores 1, 2, 4 and 8.
    cores: [Option<Parameters>; 4],
    /// LE Set Scan Parameters'.
    standard: Option<Parameters>,
    /// The scan the controller runs, as its answers said; `Some` also when
    /// that is not known, so the next start stops it first.
    pub chip: Option<Running>,
}

fn u16_at(p: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([p[at], p[at + 1]])
}

impl Scan {
    /// The guest's command `packet`, which the shadow answered with
    /// success: the parameters it stores, or the scan change it asks for.
    pub fn note(&mut self, packet: &[u8]) -> Option<Request> {
        let opcode = u16::from_le_bytes([packet[0], packet[1]]);
        let p = &packet[3..];
        match opcode {
            // Own address type, filter policy, PHYs, cores, the core it
            // sets (1, 2, 4 or 8), then for each PHY the scan type,
            // interval, window and a core value. The first PHY's are the
            // controller's: legacy scanning runs on LE 1M alone.
            MULTI_CORE_PARAMETERS if p.len() >= 5 + 7 => {
                let core = p[4].trailing_zeros() as usize;
                let slot = self.cores.get_mut(core)?;
                *slot = Some(Parameters {
                    active: p[5] == 1,
                    interval: u16_at(p, 6),
                    window: u16_at(p, 8),
                });
                None
            }
            SET_SCAN_PARAMETERS if p.len() == 7 => {
                self.standard = Some(Parameters {
                    active: p[0] == 1,
                    interval: u16_at(p, 1),
                    window: u16_at(p, 3),
                });
                None
            }
            // Flags (bit 0 enables, bit 1 filters duplicates), then at 4
            // the cores to run.
            MULTI_CORE_ENABLE if p.len() == 9 => Some(match p[0] & 1 {
                0 => Request::Stop,
                _ => Request::Start(Running {
                    parameters: self.core_parameters(p[4]),
                    duplicates_filtered: p[0] & 2 != 0,
                }),
            }),
            SET_RANDOM_ADDRESS => Some(Request::Address(p.try_into().ok()?)),
            SET_SCAN_ENABLE if p.len() == 2 => Some(match p[0] {
                0 => Request::Stop,
                _ => Request::Start(Running {
                    parameters: self.standard.unwrap_or(DEFAULT),
                    duplicates_filtered: p[1] == 1,
                }),
            }),
            _ => None,
        }
    }

    /// The parameters of the lowest core of `cores` that has them, else of
    /// any core, else the standard command's, else the defaults.
    fn core_parameters(&self, cores: u8) -> Parameters {
        let named = (0..4).filter(|&core| cores & 1 << core != 0);
        named
            .chain(0..4)
            .find_map(|core| self.cores[core])
            .or(self.standard)
            .unwrap_or(DEFAULT)
    }

    /// The controller's commands for `request`; none when it asks to stop
    /// a controller that does not scan.
    pub fn steps(&self, request: Request) -> Steps {
        let mut rest = VecDeque::new();
        if self.chip.is_some() {
            rest.push_back(policy::scan_command(SET_SCAN_ENABLE, &[0, 0]));
        }
        if let Request::Address(address) = request {
            rest.push_back(policy::scan_command(SET_RANDOM_ADDRESS, &address));
        }
        if let Request::Start(running) = request {
            let p = running.parameters;
            let [interval_low, interval_high] = p.interval.to_le_bytes();
            let [window_low, window_high] = p.window.to_le_bytes();
            rest.push_back(policy::scan_command(
                SET_SCAN_PARAMETERS,
                // Public own address, no accept list.
                &[
                    u8::from(p.active),
                    interval_low,
                    interval_high,
                    window_low,
                    window_high,
                    0,
                    0,
                ],
            ));
            rest.push_back(policy::scan_command(
                SET_SCAN_ENABLE,
                &[1, u8::from(running.duplicates_filtered)],
            ));
        }
        Steps {
            rest,
            current: None,
            request,
        }
    }

    /// The controller answered `step` with success (or a stop with Command
    /// Disallowed): its scan as that leaves it.
    pub fn answered(&mut self, step: &ChipCommand, request: Request) {
        if step.opcode() != SET_SCAN_ENABLE {
            return;
        }
        self.chip = match (step.bytes()[3], request) {
            (1, Request::Start(running)) => Some(running),
            _ => None,
        };
    }

    /// The guest's HCI Reset, which the controller answered: it scans no
    /// more, and the guest's parameters are the defaults again.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// A scan change was cut short: the controller may scan or not, so the
    /// next start stops it first.
    pub fn uncertain(&mut self) {
        self.chip.get_or_insert(Running {
            parameters: DEFAULT,
            duplicates_filtered: false,
        });
    }
}

/// Whether the controller's answer to `step` lets the change go on: a stop
/// may be answered Command Disallowed by a controller that was not scanning.
pub fn step_succeeded(step: &ChipCommand, status: u8) -> bool {
    status == 0
        || (step.opcode() == SET_SCAN_ENABLE
            && step.bytes()[3] == 0
            && status == COMMAND_DISALLOWED)
}

/// The controller's advertising reports in `event`, as the guest gets them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reports {
    /// The events for the guest.
    pub events: Vec<Vec<u8>>,
    /// The reports they carry, and those dropped.
    pub forwarded: u64,
    pub dropped: u64,
}

/// `event`'s advertising reports in the form the guest takes; `None` for an
/// event that is not one.
pub fn reports(event: &[u8]) -> Option<Reports> {
    let [LE_META, length, subevent, count, ref p @ ..] = *event else {
        return None;
    };
    let whole = usize::from(length) + 2 == event.len();
    let count = u64::from(count);
    match subevent {
        ADVERTISING_REPORT | DIRECTED_ADVERTISING_REPORT => Some(if whole && count > 0 {
            Reports {
                events: vec![event.to_vec()],
                forwarded: count,
                dropped: 0,
            }
        } else {
            Reports {
                events: Vec::new(),
                forwarded: 0,
                dropped: count.max(1),
            }
        }),
        EXTENDED_ADVERTISING_REPORT => {
            let mut events = Vec::new();
            let mut rest = if whole { p } else { &[][..] };
            for _ in 0..count {
                let Some((legacy, after)) = extended(rest) else {
                    rest = &[];
                    continue;
                };
                rest = after;
                events.extend(legacy);
            }
            let forwarded = events.len() as u64;
            Some(Reports {
                events,
                forwarded,
                dropped: count.max(1).saturating_sub(forwarded),
            })
        }
        _ => None,
    }
}

/// One report of an LE Extended Advertising Report at the start of `p`: its
/// legacy form, if it has one, and the bytes after it; `None` when `p` does
/// not hold a whole report. Event type (2 bytes), address type, address,
/// primary and secondary PHY, SID, Tx power, RSSI, periodic advertising
/// interval (2), direct address type and address, data length, data.
fn extended(p: &[u8]) -> Option<(Option<Vec<u8>>, &[u8])> {
    const FIXED: usize = 24;
    let length = usize::from(*p.get(FIXED - 1)?);
    let (report, after) = p.split_at_checked(FIXED + length)?;
    let kind = u16_at(report, 0);
    let address_type = report[2];
    let rssi = report[13];
    let data = &report[FIXED..];
    // Legacy PDUs (bit 4), with their complete data (bits 5-6 zero), as
    // the table of 7.7.65.13 maps them to legacy event types.
    let legacy_kind = match kind {
        0b001_0011 => Some(0x00),              // ADV_IND
        0b001_0101 => Some(0x01),              // ADV_DIRECT_IND
        0b001_0010 => Some(0x02),              // ADV_SCAN_IND
        0b001_0000 => Some(0x03),              // ADV_NONCONN_IND
        0b001_1011 | 0b001_1010 => Some(0x04), // SCAN_RSP
        _ => None,
    };
    // A legacy address type is 0-3; 0xFF, anonymous, has none.
    let legacy = legacy_kind
        .filter(|_| address_type <= 3 && data.len() <= LEGACY_DATA)
        .map(|legacy_kind| {
            let mut parameters = vec![ADVERTISING_REPORT, 1, legacy_kind, address_type];
            parameters.extend_from_slice(&report[3..9]);
            parameters.push(data.len() as u8);
            parameters.extend_from_slice(data);
            parameters.push(rssi);
            let mut event = vec![LE_META, parameters.len() as u8];
            event.extend_from_slice(&parameters);
            event
        });
    Some((legacy, after))
}

#[cfg(test)]
mod tests;
