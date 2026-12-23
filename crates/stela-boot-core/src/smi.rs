//! System management interrupts counted over host service turns, so that a
//! slow turn's line (`HOST SERVICE SLOW ... smis=`) confirms or refutes
//! that firmware SMIs, stretched by processors that never answer them,
//! took its time. Intel counts them in `MSR_SMI_COUNT` (SDM Vol. 4, every
//! family 06H processor since Nehalem); the read is probed, and a refused
//! one means no counter. AMD documents no counter register: its SMIs are a
//! core performance event, which the profile's counters own, so AMD
//! processors report none.

use alloc::{format, string::String};
use core::fmt;

/// Intel's `MSR_SMI_COUNT`; bits 31:0 count.
pub const INTEL_SMI_COUNT: u32 = 0x34;

/// The counter register of a processor whose vendor is Intel or not.
pub fn counter(intel: bool) -> Option<u32> {
    intel.then_some(INTEL_SMI_COUNT)
}

/// The SMIs between two reads of the counter, across its wrap.
pub fn taken(before: u64, after: u64) -> u32 {
    (after as u32).wrapping_sub(before as u32)
}

/// SMIs in one heartbeat from which they get a line ([`taken_line`]): a PC
/// takes a few for its embedded controller, each well under a millisecond.
pub const MANY: u32 = 16;

/// Where an Intel chipset's `SMI_EN` and `SMI_STS` lie from the PM1a event
/// block, the start of its ACPI registers (300 Series PCH datasheet Vol. 2,
/// "Power Management I/O"; at the same place since ICH).
pub const ENABLE_OFFSET: u16 = 0x30;
pub const STATUS_OFFSET: u16 = 0x34;

/// `SMI_EN`'s bits that let a source raise an SMI by itself.
const SOURCES: [(u32, &str); 9] = [
    (3, "legacy-usb"),
    (4, "sleep"),
    (5, "command-port"),
    (6, "software-timer"),
    (13, "tco"),
    (14, "periodic"),
    (17, "legacy-usb2"),
    (18, "intel-usb2"),
    (31, "xhci"),
];

/// Which sources the firmware lets raise SMIs, and those with their status
/// set now. Read only: the firmware owns both registers.
pub fn sources_line(enable: u32, status: u32) -> String {
    let named = |value: u32| {
        let names: alloc::vec::Vec<&str> = SOURCES
            .iter()
            .filter(|(bit, _)| value >> bit & 1 != 0)
            .map(|&(_, name)| name)
            .collect();
        match names.is_empty() {
            true => String::from("-"),
            false => names.join("+"),
        }
    };
    format!(
        "HOST SMI sources enable={enable:#010x} ({}) status={status:#010x} ({}) global={}\n",
        named(enable),
        named(status),
        enable & 1
    )
}

/// The SMIs a heartbeat of `milliseconds` counted, where there were
/// [`MANY`]: each holds every processor while the firmware's code runs, so
/// macOS, its picture and its clock's timers stand still meanwhile.
pub fn taken_line(count: u32, milliseconds: u64) -> Option<String> {
    (count >= MANY).then(|| {
        format!(
            "HOST SMI taken={count} in {}.{} s: the firmware's own code held every processor \
             that often\n",
            milliseconds / 1000,
            milliseconds % 1000 / 100
        )
    })
}

/// `SMI_EN`'s timers, which raise SMIs over and over by themselves: a
/// firmware that polls in its own code runs one until an operating system
/// enters ACPI mode.
pub const TIMERS: u32 = (1 << 6) | (1 << 14);
/// How long a boot times the SMIs of a [`TIMERS`] source: the slowest of the
/// software timer's rates is one every 64 ms.
pub const TIMED_MS: u64 = 80;

/// How long SMIs held the processor that timed them, in TSC ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    pub count: u32,
    pub total: u64,
    pub longest: u64,
}

impl Held {
    /// `count` SMIs lie within `ticks` between two looks at the counter.
    pub fn add(&mut self, count: u32, ticks: u64) {
        self.count = self.count.saturating_add(count);
        self.total = self.total.saturating_add(ticks);
        self.longest = self.longest.max(ticks);
    }

    /// The line of a look `milliseconds` long, where an SMI came in it.
    pub fn line(&self, milliseconds: u64, tsc_hz: u64) -> Option<String> {
        let mhz = tsc_hz / 1_000_000;
        if self.count == 0 || mhz == 0 {
            return None;
        }
        Some(format!(
            "HOST SMI timed over {milliseconds} ms: {} held every processor {} us each, {} us at \
             most\n",
            self.count,
            self.total / mhz / u64::from(self.count),
            self.longest / mhz,
        ))
    }
}

/// The FADT's `SMI_CMD` (ACPI 6.5 table 5.9, offset 48, four bytes): the
/// I/O port whose writes call the firmware's system management code, as
/// its AML and ACPI's enable do. `None` where the FADT has none.
pub fn command_port(fadt: &[u8]) -> Option<u16> {
    let bytes: [u8; 4] = fadt.get(48..52)?.try_into().ok()?;
    u16::try_from(u32::from_le_bytes(bytes))
        .ok()
        .filter(|&port| port != 0)
}

/// Where the processors other than the boot processor are while the
/// firmware's system management code runs: one in wait-for-SIPI takes no
/// SMI, and a handler that waits for every processor waits for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Others {
    /// Parked in an idle loop that answers SMIs.
    pub parked: u32,
    /// In INIT's wait-for-SIPI state.
    pub waiting: u32,
    /// Started as PEs' processors, or parked after them.
    pub started: bool,
}

impl fmt::Display for Others {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.started {
            true => f.write_str("other processors started"),
            false => write!(
                f,
                "other processors parked={} wait_for_sipi={}",
                self.parked, self.waiting
            ),
        }
    }
}

/// The writes to `SMI_CMD` a boot made, for their log lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommandWrites {
    pub count: u32,
    pub slowest_micros: u64,
    pub total_micros: u64,
}

/// The first writes each get a line; later ones only when slow.
pub const LOGGED_WRITES: u32 = 16;
/// A write this slow gets a line whatever its number: a handler that waits
/// for absent processors takes its timeouts, a second or more each.
pub const SLOW_MICROS: u64 = 100_000;

impl CommandWrites {
    /// Count a write of `value` to `port` by `by` that took `micros`, with
    /// `others` as they were; its line, for the first writes and slow ones.
    pub fn record(
        &mut self,
        port: u16,
        value: u32,
        by: &str,
        micros: u64,
        others: Others,
    ) -> Option<String> {
        self.count = self.count.saturating_add(1);
        self.total_micros = self.total_micros.saturating_add(micros);
        self.slowest_micros = self.slowest_micros.max(micros);
        (self.count <= LOGGED_WRITES || micros >= SLOW_MICROS).then(|| {
            format!(
                "ACPI SMI write {} port={port:#x} value={value:#x} by {by} returned in {}.{:03} \
                 ms; {others}; all writes {} ms, slowest {} ms\n",
                self.count,
                micros / 1000,
                micros % 1000,
                self.total_micros / 1000,
                self.slowest_micros / 1000,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sources_line_names_what_may_raise_an_smi() {
        assert_eq!(
            sources_line(0x8000_6023, 0x4000),
            "HOST SMI sources enable=0x80006023 (command-port+tco+periodic+xhci) \
             status=0x00004000 (periodic) global=1\n"
        );
        assert_eq!(
            sources_line(0, 0),
            "HOST SMI sources enable=0x00000000 (-) status=0x00000000 (-) global=0\n"
        );
    }

    #[test]
    fn timed_smis_get_a_line_with_their_mean_and_their_longest() {
        let mut held = Held::default();
        assert_eq!(held.line(80, 2_808_000_000), None);
        held.add(1, 2808 * 500);
        held.add(1, 2808 * 700);
        assert_eq!(
            held.line(80, 2_808_000_000).unwrap(),
            "HOST SMI timed over 80 ms: 2 held every processor 600 us each, 700 us at most\n"
        );
        assert_eq!(held.line(80, 0), None);
    }

    #[test]
    fn only_a_heartbeat_with_many_smis_gets_a_line() {
        assert_eq!(taken_line(MANY - 1, 10_000), None);
        assert_eq!(
            taken_line(100, 10_040).unwrap(),
            "HOST SMI taken=100 in 10.0 s: the firmware's own code held every processor that \
             often\n"
        );
    }

    #[test]
    fn the_smi_command_port_is_read_from_the_fadt() {
        let mut fadt = alloc::vec![0u8; 116];
        assert_eq!(command_port(&fadt), None);
        fadt[48] = 0xb2;
        assert_eq!(command_port(&fadt), Some(0xb2));
        fadt[50] = 1;
        assert_eq!(command_port(&fadt), None, "wider than a port");
        assert_eq!(command_port(&fadt[..50]), None);
    }

    #[test]
    fn the_first_writes_and_every_slow_one_get_a_line() {
        let mut writes = CommandWrites::default();
        let others = Others {
            parked: 7,
            waiting: 0,
            started: false,
        };
        let first = writes
            .record(0xb2, 0xa0, "\\_SB.PCI0.LPCB.EC0._REG", 2_003_100, others)
            .unwrap();
        assert_eq!(
            first,
            "ACPI SMI write 1 port=0xb2 value=0xa0 by \\_SB.PCI0.LPCB.EC0._REG returned in \
             2003.100 ms; other processors parked=7 wait_for_sipi=0; all writes 2003 ms, \
             slowest 2003 ms\n"
        );
        for _ in 1..LOGGED_WRITES {
            assert!(writes.record(0xb2, 1, "x", 20, others).is_some());
        }
        assert_eq!(writes.record(0xb2, 1, "x", 20, others), None);
        assert!(
            writes
                .record(0xb2, 1, "x", SLOW_MICROS, others)
                .unwrap()
                .starts_with("ACPI SMI write 18 ")
        );
        assert_eq!(
            Others {
                started: true,
                ..others
            }
            .to_string(),
            "other processors started"
        );
    }

    #[test]
    fn only_intel_has_the_counter() {
        assert_eq!(counter(true), Some(0x34));
        assert_eq!(counter(false), None);
    }

    #[test]
    fn taken_counts_across_the_wrap_of_the_low_word() {
        assert_eq!(taken(5, 9), 4);
        assert_eq!(taken(0xffff_fffe, 0x1_0000_0001), 3);
        // Bits above 31 are reserved and ignored.
        assert_eq!(taken(0xdead_0000_0000_0007, 7), 0);
    }
}
