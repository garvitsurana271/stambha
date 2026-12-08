//! The record that turns native Wi-Fi off after a macOS panic in its
//! drivers, so one panicking boot does not leave the PC panicking at every
//! boot after it.
//!
//! The boot whose guest panics with one of the native Wi-Fi path's drivers
//! ([`Driver`]) in the panic's "Kernel Extensions in backtrace" writes a
//! [`RECORD`] line in its log (`stela-boot`'s guest watch). The next boot
//! reads it back with the loader's other records of the earlier boot
//! (`stela-boot`'s `log_file`, handed to the engine), and where native
//! Wi-Fi would be on by default it is off, macOS getting the USB Ethernet
//! bridge as with `--no-wifi-native`. A boot that does not present the chip
//! writes the record again, kept, so the boots after it stay off too.
//!
//! The record ends when a boot presents the chip again (`--wifi-native`,
//! which follows no record) and macOS starts its Wi-Fi drivers
//! (`AppleOLYHAL::start`'s entry line, [`STARTED`]) with no panic recorded
//! after them: [`earlier`] then finds no record. A record names this build
//! ([`BUILD`]); one of another build, a newer fix to try, is passed over
//! and the chip presented again by default.
use alloc::{format, string::String};

/// What each record line starts with, after the log's time stamp.
pub const RECORD: &str = "WIFI NATIVE RECORD ";
/// The build whose records this one follows.
pub const BUILD: &str = "0.6.5";
/// The BCM WLAN driver's bundle, as the kernel names it.
const DEXT: &str = "com.apple.DriverKit-AppleBCMWLAN";
/// The guest console line `AppleOLYHAL::start` begins with (its entry
/// IOLog, `"%s::%s: entry with provider %p"`): the native Wi-Fi drivers
/// started.
pub const STARTED: &str = "AppleOLYHAL::start: entry";

/// A macOS driver of the native Wi-Fi path, by its kext's bundle
/// identifier, as a panic log's "Kernel Extensions in backtrace" names it.
/// None of them is loaded without the path: their nodes are hidden
/// (`stela_loader::devices::admit_native_wifi`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    /// `AppleOLYHAL`, the WLAN chip's platform HAL on `/arm-io/wlan`.
    OlyHal,
    /// `AppleBCMWLANCore`, `AppleBCMWLANBusInterfacePCIe` and the rest of
    /// the BCM WLAN family.
    BcmWlan,
    /// `AppleMultiFunctionManager` on `/amfm`, which powers the chip and
    /// enables its port.
    MultiFunctionManager,
    /// `AppleEmbeddedPCIE`, the root complex's common driver.
    EmbeddedPcie,
    /// `AppleT8112PCIe`, the T8112 root complex's own driver.
    T8112Pcie,
}

impl Driver {
    const ALL: [Self; 5] = [
        Self::OlyHal,
        Self::BcmWlan,
        Self::MultiFunctionManager,
        Self::EmbeddedPcie,
        Self::T8112Pcie,
    ];

    /// The bundle identifier, or for [`Self::BcmWlan`] the family's prefix.
    pub fn id(self) -> &'static str {
        match self {
            Self::OlyHal => "com.apple.driver.AppleOLYHAL",
            Self::BcmWlan => "com.apple.driver.AppleBCMWLAN",
            Self::MultiFunctionManager => "com.apple.driver.AppleMultiFunctionManager",
            Self::EmbeddedPcie => "com.apple.driver.AppleEmbeddedPCIE",
            Self::T8112Pcie => "com.apple.driver.AppleT8112PCIe",
        }
    }

    /// The driver a kext's bundle identifier is: its own, or one of the
    /// BCM WLAN family's.
    fn of_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|driver| match driver {
            Self::BcmWlan => id.starts_with(driver.id()),
            _ => id == driver.id(),
        })
    }

    fn word(self) -> &'static str {
        self.id().trim_start_matches("com.apple.driver.")
    }

    fn of_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|driver| driver.word() == word)
    }
}

/// The native Wi-Fi driver a line of a guest panic log names as a kext in
/// the panic's backtrace: `com.apple.driver.AppleOLYHAL(1.0)[UUID]@0x...`,
/// after its indentation. A `dependency:` line names a kext the one in the
/// backtrace links against, not one on the stack, and counts for nothing.
/// The BCM WLAN driver runs outside the kernel, in its own process: its
/// crashes panic the kernel with a line that names its server or bundle
/// (boot 48) and no kext of the path in the backtrace.
pub fn panic_driver(line: &str) -> Option<Driver> {
    if line.contains("has crashed too many times")
        && (line.contains("com.apple.bcmwlan") || line.contains(DEXT))
    {
        return Some(Driver::BcmWlan);
    }
    let (id, rest) = line.trim_start().split_once('(')?;
    // A version, then the UUID in brackets: no other line has this shape.
    rest.contains(")[").then(|| Driver::of_id(id))?
}

/// The crashes of the BCM WLAN driver this boot, as the kernel counts them
/// when it starts the driver: `Driver com.apple.DriverKit-AppleBCMWLAN has
/// crashed 2 time(s)`.
pub fn driver_crashes(line: &str) -> Option<u32> {
    let (_, rest) = line.split_once(DEXT)?;
    let (count, _) = rest.strip_prefix(" has crashed ")?.split_once(" time(s)")?;
    count.parse().ok()
}

/// One record line: macOS panicked in `driver`'s code with native Wi-Fi on
/// this boot (`kept` false), or this boot kept native Wi-Fi off after such
/// a panic (`kept`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub driver: Driver,
    pub kept: bool,
}

impl Record {
    /// The log line, without the time stamp the log adds.
    pub fn line(self) -> String {
        format!(
            "{RECORD}{} driver={} build={BUILD}\n",
            if self.kept { "kept-off" } else { "panicked" },
            self.driver.word()
        )
    }

    /// The record of one log line, of any build: `Some(None)` for one of
    /// another build. Only a line that is the record itself counts, not one
    /// that quotes it.
    fn parse(line: &str) -> Option<Option<Self>> {
        let line = unstamped(line);
        let mut words = line.strip_prefix(RECORD)?.split_ascii_whitespace();
        let kept = match words.next()? {
            "panicked" => false,
            "kept-off" => true,
            _ => return None,
        };
        let driver = Driver::of_word(words.next()?.strip_prefix("driver=")?)?;
        let build = words.next()?.strip_prefix("build=")?;
        Some((build == BUILD).then_some(Self { driver, kept }))
    }

    /// What the record tells, for the boot's own lines: words that are no
    /// record themselves, so no later boot takes such a line for one.
    pub fn told(self) -> String {
        format!(
            "macOS panicked in {} with native Wi-Fi on",
            self.driver.id()
        )
    }
}

/// A log line without the `[  12.345] ` stamp the log adds.
fn unstamped(line: &str) -> &str {
    let line = line.trim_start();
    match line.strip_prefix('[') {
        Some(stamped) => stamped.split_once("] ").map_or(line, |(_, rest)| rest),
        None => line,
    }
}

/// The record the earlier boots in `stream`, the log's newest bytes read
/// before this boot's marker line joins them, leave this one. The newest
/// boot that tells decides: one with a record line gives its last (none for
/// another build's), one whose macOS started its native Wi-Fi drivers
/// ([`STARTED`]) without a record gives none. A boot that tells neither,
/// one that never presented the chip or stopped before macOS, passes the
/// decision to the boot before it.
pub fn earlier(stream: &[u8]) -> Option<Record> {
    let text = String::from_utf8_lossy(stream);
    for boot in stela_contracts::log_names::split_boots(&text)
        .into_iter()
        .rev()
    {
        let mut started = false;
        let mut record = None;
        for line in boot.lines() {
            if let Some(found) = Record::parse(line) {
                record = Some(found);
            } else if guest(line).is_some_and(|text| text.contains(STARTED)) {
                started = true;
            }
        }
        match record {
            Some(found) => return found,
            None if started => return None,
            None => {}
        }
    }
    None
}

/// The guest console text of a log line (`GUEST| `), if it is one.
fn guest(line: &str) -> Option<&str> {
    unstamped(line).strip_prefix("GUEST| ")
}

#[cfg(test)]
mod tests;
