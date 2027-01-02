//! What the update sites did, for the boot log.
//!
//! A site is reached a few times in an update, but its code may also end
//! functions of other programs, so an event is kept as a kind and a number
//! and only becomes text when it is reported. Each kind is reported once,
//! with the first number it came with.
use super::factory_data::{FUNCTIONS, Unread};
use super::local_policy;
use super::reduced_security;
use super::{String, Vec, eapfs, format};
use core::fmt;

/// An event, less its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// The eAPFS check of site `.0` answered yes.
    Eapfs(usize),
    /// It answered no to a caller that is not the latch, this far from it.
    EapfsCaller(usize),
    /// It answered no to a caller that cannot be read.
    EapfsUnread(usize),
    /// Full security became reduced at site `.0`.
    ReducedSecurity(usize),
    /// The mode went to a caller of another shape, this far from the site.
    ReducedSecurityCaller(usize),
    /// Its caller cannot be read.
    ReducedSecurityUnread(usize),
    /// The caller's variable cannot be written.
    ReducedSecurityKept(usize),
    /// Function `.0` returned no error.
    FactoryData(usize),
    /// Function `.0`'s error stayed, at this address.
    FactoryDataKept(usize),
    /// Code that ends as one of the functions does is another one.
    FactoryDataOther,
    /// Two of the functions match one `retab`.
    FactoryDataTwo,
    /// The guest was asked to page in function `.0`, at this address.
    FactoryDataPagedIn(usize),
    /// Function `.0` could not be read, at this address.
    FactoryDataUnread(usize, Unread),
    /// Callback `.0` of a LocalPolicy chain of build `.1` answered success.
    LocalPolicy(usize, usize),
    /// Callback `.0` was called for another chain.
    OtherChain(usize),
}

/// A PE's events: those seen, and how many of them were reported.
#[derive(Debug, Default)]
pub(super) struct Log {
    seen: Vec<(Kind, u64)>,
    reported: usize,
}

impl Log {
    pub(super) fn note(&mut self, kind: Kind, value: u64) {
        if self.seen.iter().all(|&(seen, _)| seen != kind) {
            self.seen.push((kind, value));
        }
    }

    /// The events not reported yet, a line each.
    pub(super) fn take(&mut self) -> Vec<String> {
        let new = &self.seen[self.reported..];
        self.reported = self.seen.len();
        new.iter().map(|&(kind, value)| kind.line(value)).collect()
    }
}

/// A signed distance in hex.
struct Distance(u64);

impl fmt::Display for Distance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let distance = self.0 as i64;
        let sign = if distance < 0 { '-' } else { '+' };
        write!(f, "{sign}{:#x}", distance.unsigned_abs())
    }
}

/// A factory data function's name in the log.
fn name(function: usize) -> String {
    let function = &FUNCTIONS[function];
    format!("{} {}", function.image, function.name)
}

impl Kind {
    fn line(self, value: u64) -> String {
        match self {
            Self::Eapfs(site) => format!(
                "eapfs: the Data volume supports eAPFS ({})",
                eapfs::SITES[site].build
            ),
            Self::EapfsCaller(site) => format!(
                "eapfs: did nothing, the check returned to a caller of another shape at {} ({})",
                Distance(value),
                eapfs::SITES[site].build
            ),
            Self::EapfsUnread(site) => format!(
                "eapfs: did nothing, the check's caller at {} cannot be read ({})",
                Distance(value),
                eapfs::SITES[site].build
            ),
            Self::ReducedSecurityUnread(site) => format!(
                "reduced security: did nothing, the mode's caller at {} cannot be read ({})",
                Distance(value),
                reduced_security::SITES[site].build
            ),
            Self::ReducedSecurityKept(site) => format!(
                "reduced security: full security stayed, its variable cannot be written ({})",
                reduced_security::SITES[site].build
            ),
            Self::ReducedSecurity(site) => format!(
                "reduced security: a full security mode became reduced ({})",
                reduced_security::SITES[site].build
            ),
            Self::ReducedSecurityCaller(site) => format!(
                "reduced security: did nothing, the mode went to a caller of another shape at {} ({})",
                Distance(value),
                reduced_security::SITES[site].build
            ),
            Self::FactoryData(function) => {
                format!("factory data: {} returned no error", name(function))
            }
            Self::FactoryDataKept(function) => format!(
                "factory data: {}'s error stayed, {value:#x} cannot be read or written",
                name(function)
            ),
            Self::FactoryDataOther => {
                "factory data: did nothing, a function that ends as a known one is another".into()
            }
            Self::FactoryDataTwo => {
                "factory data: did nothing, two known functions match one return".into()
            }
            Self::FactoryDataPagedIn(function) => format!(
                "factory data: the guest pages in {} at {value:#x}, to be recognized",
                name(function)
            ),
            Self::FactoryDataUnread(function, unread) => format!(
                "factory data: did nothing, what may be {} cannot be read at {value:#x}: {}",
                name(function),
                unread.why()
            ),
            Self::LocalPolicy(callback, build) => format!(
                "LocalPolicy: the {} callback answered success (libbootpolicy {})",
                local_policy::CALLBACKS[callback].name,
                local_policy::BUILDS[build].name
            ),
            Self::OtherChain(callback) => format!(
                "LocalPolicy: did nothing, the {} callback was for a chain not known",
                local_policy::CALLBACKS[callback].name
            ),
        }
    }
}
