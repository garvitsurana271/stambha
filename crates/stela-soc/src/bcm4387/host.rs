//! What the chip asks of the host's own Wi-Fi station, and how the
//! station's answers reach the guest. The boot's network service gives the
//! chip a [`HostView`] each turn (the station's address, link, association,
//! latest scan list and join outcome) and carries out the [`HostCommand`]s
//! it returns (`stela-boot` `engine/network.rs`), so everything here runs,
//! and is tested, without the host's hardware.
//!
//! Scans: the guest's `escan` is answered with every BSS the station's
//! latest scan heard, at once when the station has a list, and the station
//! is asked for a new scan at most once per [`HOST_SCAN_MS`]. With no list
//! yet the answer waits for the station's next scan, up to
//! [`SCAN_WAIT_MS`], as the firmware's own scan would take its time. A
//! station that holds an association keeps its latest list, which then
//! goes on answering: the BSS joined is always in it.
//!
//! Joins: on a Mac the driver hands the chip's own supplicant the key, and
//! the chip joins. Here the key the guest gave ([`Credential`]: a PMK or a
//! passphrase through `WLC_SET_WSEC_PMK`, an SAE password through
//! `sae_password` or `wsec_info`, none for an open network) goes to the
//! host station's join ([`stela_drivers::net::Link::join_network`]), whose
//! supplicant runs the handshake, and its outcome comes back as the
//! firmware's events: joined, a wrong key, a network not found, a refusal,
//! or no outcome within [`JOIN_WAIT_MS`]. Once joined, the station's link
//! loss is the guest's unless the station is back within
//! [`RECONNECT_GRACE_MS`] (its keeper rejoins by itself, as a firmware's
//! roam would), a move to another BSS of the network is a roam, and the
//! BSS's signal follows the station's scans.
//!
//! The guest's network is its USB Ethernet adapter's until macOS has joined
//! through the chip, the chip's from then on, and the adapter's again once
//! macOS has left for [`RETURN_MS`] or the chip fell back
//! (`Bcm4387::carrying`). So a macOS that only scans, whose join fails, or
//! that has no Wi-Fi driver (an installer) is online like one without the
//! chip.
//!
//! Fallback: [`Watch`] decides when macOS's Wi-Fi driver cannot use the
//! chip; the chip then stops owning the guest's network, which goes back
//! to the USB Ethernet bridge (`AppleDevices::network_carrier`), refuses
//! joins, lists no networks, and fails the setup of a driver that starts
//! again, so a driver that crashes cannot crash until macOS panics.
use super::msgbuf::JoinFailure;
use super::{Bcm4387, Bss, Request, Scanned};
use alloc::{format, string::String, vec::Vec};
use core::fmt;
use stela_drivers::net::Join;
use stela_drivers::net::wifi::network::Secret;
use zeroize::Zeroizing;

/// The longest a guest's scan waits for the station's first list.
pub const SCAN_WAIT_MS: u64 = 8_000;
/// The shortest gap between two scans the chip asks of the station.
pub const HOST_SCAN_MS: u64 = 10_000;
/// The longest a guest's join waits for the station's outcome. macOS gives
/// a join 17 s (`WCLJoinManager::getJoinTimeOut`), and a link that comes up
/// after that is one it leaves, so it hears of the timeout before. The
/// station goes on with the network: macOS's next try finds it joined.
pub const JOIN_WAIT_MS: u64 = 15_000;
/// How long the guest stays joined while the station has lost the network,
/// as a firmware's own roam rides out a beacon loss: the station's keeper
/// joins again by itself (a 100 ms pause, its scan, its join and handshake),
/// and a station back on the network within this is no link loss to macOS.
pub const RECONNECT_GRACE_MS: u64 = 15_000;

/// The host station as one service turn sees it.
pub struct HostView<'a> {
    /// A millisecond clock that never goes back.
    pub now_ms: u64,
    /// The station's address, which the guest's frames leave with.
    pub station: [u8; 6],
    /// Whether the station's link is up.
    pub carrier: bool,
    /// The BSS the station is associated with, its port open.
    pub association: Option<&'a Scanned>,
    /// The station's scan count ([`stela_drivers::net::Link::scan_generation`])
    /// and its latest list.
    pub scan_generation: u64,
    pub scan: &'a [Scanned],
    /// What a join the station ran came to, since the last turn.
    pub join: Option<&'a Join>,
    /// Whether macOS has its USB Ethernet interface up: its network stack
    /// runs.
    pub guest_alive: bool,
    /// How many times macOS's kernel said its Wi-Fi driver has crashed.
    pub driver_crashes: u32,
}

/// What the station is asked to do for the guest.
#[derive(Debug)]
pub enum HostCommand {
    /// Scan soon ([`stela_drivers::net::Link::request_scan`]).
    Scan,
    /// Join `ssid` with `secret` ([`stela_drivers::net::Link::join_network`]).
    Join { ssid: Vec<u8>, secret: Secret },
}

/// The key the guest gave for a join.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    /// An open network: `wsec` and `wpa_auth` both 0.
    Open,
    /// A WPA passphrase or SAE password, or 64 hex digits of a PSK.
    Passphrase(Zeroizing<Vec<u8>>),
    /// The 32-byte PMK.
    Pmk(Zeroizing<[u8; 32]>),
    /// A protected network with no key given.
    Missing,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind())
    }
}

/// `BRCMF_WSEC_PASSPHRASE`: the key of `brcmf_wsec_pmk_le` is a passphrase.
const WSEC_PASSPHRASE: u16 = 1;
/// `wl_wsec_info_t`'s version and the type of its PMK and password TLV, as
/// `AppleBCMWLANJoinAdapter::setAssocWsecInfoPMKPassword` builds it (26B123
/// DriverKit driver, 0x100041d08): a structure of version 0x100 and its
/// length, with the PMK's length and offset at 0x1c and the password's at
/// 0x20, both offsets from the structure. `setKey` (0x10003ee24) sends it
/// after the same password through `WLC_SET_WSEC_PMK`.
const WSEC_INFO_VERSION: u8 = 1;
const WSEC_INFO_PMK_PASSWORD: u16 = 0x108;
const WSEC_INFO_PMK_AT: usize = 0x1c;
const WSEC_INFO_PASSWORD_AT: usize = 0x20;

impl Credential {
    /// `WLC_SET_WSEC_PMK`'s `brcmf_wsec_pmk_le`: the key's length, its
    /// flags, then the key: a passphrase when flagged so, else a 32-byte
    /// PMK or 64 hex digits of one.
    pub fn from_wsec_pmk(input: &[u8]) -> Option<Self> {
        let length = usize::from(u16::from_le_bytes([*input.first()?, *input.get(1)?]));
        let flags = u16::from_le_bytes([*input.get(2)?, *input.get(3)?]);
        let key = input.get(4..4 + length)?;
        if flags & WSEC_PASSPHRASE != 0 || length == 64 {
            Some(Self::Passphrase(Zeroizing::new(key.to_vec())))
        } else {
            Some(Self::Pmk(Zeroizing::new(key.try_into().ok()?)))
        }
    }

    /// `wsec_info`'s `wl_wsec_info_t`: version, two pad bytes, the TLV
    /// count, then TLVs of a 16-bit type and length; its PMK and password
    /// TLV's password, or its 32-byte PMK when it has no password.
    pub fn from_wsec_info(value: &[u8]) -> Option<Self> {
        if *value.first()? != WSEC_INFO_VERSION {
            return None;
        }
        let mut rest = value.get(4..)?;
        for _ in 0..*value.get(3)? {
            let kind = u16::from_le_bytes([*rest.first()?, *rest.get(1)?]);
            let length = usize::from(u16::from_le_bytes([*rest.get(2)?, *rest.get(3)?]));
            let data = rest.get(4..4 + length)?;
            if kind == WSEC_INFO_PMK_PASSWORD {
                let part = |at: usize| {
                    let half = |at: usize| {
                        let bytes = data.get(at..at + 2)?;
                        Some(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
                    };
                    let (length, offset) = (half(at)?, half(at + 2)?);
                    data.get(offset..offset + length)
                        .filter(|part| !part.is_empty())
                };
                return match part(WSEC_INFO_PASSWORD_AT) {
                    Some(password) => Some(Self::Passphrase(Zeroizing::new(password.to_vec()))),
                    None => Some(Self::Pmk(Zeroizing::new(
                        part(WSEC_INFO_PMK_AT)?.try_into().ok()?,
                    ))),
                };
            }
            rest = &rest[4 + length..];
        }
        None
    }

    /// What kind of key it is, for the log: never the key.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Passphrase(_) => "passphrase",
            Self::Pmk(_) => "PMK",
            Self::Missing => "no key",
        }
    }

    /// The host station's secret; none for a key it cannot use.
    pub fn secret(&self) -> Option<Secret> {
        match self {
            Self::Open => Some(Secret::Open),
            Self::Passphrase(text) => Secret::parse(text).ok(),
            Self::Pmk(pmk) => Some(Secret::Psk(pmk.clone())),
            Self::Missing => None,
        }
    }
}

/// How long macOS's network may run (its USB Ethernet interface up) with
/// its Wi-Fi driver never touching the chip: both drivers start in the same
/// phase of its boot.
pub const DRIVER_START_MS: u64 = 120_000;
/// How long macOS's Wi-Fi driver may take from its first touch of the chip
/// to bringing its interface up (`WLC_UP`): the firmware download, the
/// boot and the bring-up iovars, under emulation.
pub const BRING_UP_MS: u64 = 240_000;
/// How long macOS's network may run with its Wi-Fi driver touching the chip
/// and never starting its firmware: `AppleOLYHAL` leaves the Wi-Fi of a
/// driver that failed to start down and tries it again every 10 s, without
/// a reset.
pub const FIRMWARE_START_MS: u64 = 120_000;
/// How long the interface stays up before the resets before it no longer
/// count: a driver that comes up and fails again soon after loops too.
pub const STEADY_MS: u64 = 60_000;
/// How long the chip's messages may wait for macOS's driver to take them
/// (a full completion ring, an ioctl answer with no buffer posted for it)
/// once its interface came up.
pub const STALL_MS: u64 = 120_000;
/// How long after macOS left its Wi-Fi network its USB Ethernet cable is
/// plugged in again: a macOS that joins again, the same network or
/// another, has by then, and keeps one way to its network.
pub const RETURN_MS: u64 = 10_000;
/// How long a refusal of the model's (a DMA address with no mapping) may
/// last before the chip falls back for it.
pub const REFUSED_MS: u64 = 5_000;
/// How often the boot log gets a line of what macOS's driver and the chip
/// said to each other.
pub const ACTIVITY_MS: u64 = 1_000;
/// How many chip resets (PERST#, a link down or a Function Level Reset)
/// macOS may make without the interface staying up ([`STEADY_MS`]) before
/// the chip counts as failing in a loop. A driver's start makes one or two
/// (`AppleBCMWLANBusInterfacePCIe::reset` halts the chip with its port off).
pub const MAX_RESETS: u32 = 3;
/// How many crashes of its driver the chip falls back after: XNU panics at
/// the fourth (boot 48).
pub const MAX_CRASHES: u32 = 2;

/// How far macOS's Wi-Fi driver got with the chip ([`Watch::check`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct Progress {
    /// It read or wrote the chip's BARs.
    pub touched: bool,
    /// The modeled firmware started.
    pub booted: bool,
    /// It brought the interface up.
    pub up: bool,
    /// The chip's messages wait for it now.
    pub stalled: bool,
    /// The resets since the interface last stayed up.
    pub resets: u32,
    /// The driver's crashes this boot.
    pub crashes: u32,
}

/// The deadlines that decide macOS's Wi-Fi driver cannot use the chip, so
/// the guest's network falls back to the USB Ethernet bridge: no driver
/// once macOS's network runs, a bring-up that never ends, a driver that
/// stopped taking the chip's messages, or reset loops. A refusal of the
/// model's own, or a message it cannot answer, falls back at once
/// (`Bcm4387::fail`).
#[derive(Debug, Default)]
pub struct Watch {
    alive_ms: Option<u64>,
    touched_ms: Option<u64>,
    stalled_ms: Option<u64>,
    up_ms: Option<u64>,
    steady: bool,
}

impl Watch {
    /// Whether the interface had stayed up for [`STEADY_MS`] at the last
    /// check, so that the resets before it no longer count.
    pub fn steady(&self) -> bool {
        self.steady
    }

    /// Why the chip has failed at `now_ms`, if it has; `guest_alive` is
    /// whether macOS's network runs.
    pub fn check(&mut self, now_ms: u64, guest_alive: bool, progress: Progress) -> Option<String> {
        if progress.crashes >= MAX_CRASHES {
            return Some(format!(
                "macOS's Wi-Fi driver crashed {} times",
                progress.crashes
            ));
        }
        if progress.resets > MAX_RESETS {
            return Some(format!(
                "macOS's Wi-Fi driver reset the chip {} times",
                progress.resets
            ));
        }
        if guest_alive {
            self.alive_ms.get_or_insert(now_ms);
        }
        if !progress.touched {
            self.touched_ms = None;
            return self
                .alive_ms
                .filter(|&alive| now_ms >= alive.saturating_add(DRIVER_START_MS))
                .map(|_| {
                    format!(
                        "macOS's network has run for {} s and its Wi-Fi driver never touched the chip",
                        DRIVER_START_MS / 1000
                    )
                });
        }
        let touched = *self.touched_ms.get_or_insert(now_ms);
        if !progress.booted
            && self
                .alive_ms
                .is_some_and(|alive| now_ms >= alive.max(touched).saturating_add(FIRMWARE_START_MS))
        {
            return Some(format!(
                "macOS's Wi-Fi driver touched the chip and started no firmware within {} s",
                FIRMWARE_START_MS / 1000
            ));
        }
        if !progress.up {
            return (now_ms >= touched.saturating_add(BRING_UP_MS)).then(|| {
                format!(
                    "macOS's Wi-Fi driver brought no interface up within {} s of touching the chip \
                     ({})",
                    BRING_UP_MS / 1000,
                    if progress.booted {
                        "after the firmware started"
                    } else {
                        "the firmware never started"
                    }
                )
            });
        }
        let up = *self.up_ms.get_or_insert(now_ms);
        self.steady = now_ms >= up.saturating_add(STEADY_MS);
        if !progress.stalled {
            self.stalled_ms = None;
            return None;
        }
        let since = *self.stalled_ms.get_or_insert(now_ms);
        (now_ms >= since.saturating_add(STALL_MS)).then(|| {
            format!(
                "macOS's Wi-Fi driver has taken none of the chip's messages for {} s",
                STALL_MS / 1000
            )
        })
    }

    /// A chip reset: the driver's bring-up starts again from its next touch.
    /// So does the wait for a driver: after a late reset (macOS powering
    /// off in boot 46) it had long passed.
    pub fn rearm(&mut self) {
        self.alive_ms = None;
        self.touched_ms = None;
        self.stalled_ms = None;
        self.up_ms = None;
        self.steady = false;
    }
}

/// A guest scan waiting for the station's list.
#[derive(Debug, Clone, Copy)]
struct PendingScan {
    sync_id: u16,
    asked_ms: u64,
    generation: u64,
}

/// A guest join the station runs.
#[derive(Debug, Clone)]
struct PendingJoin {
    ssid: Vec<u8>,
    asked_ms: u64,
    /// The station said it joined; the chip waits for its association.
    joined: bool,
}

/// What the guest asked of the station and waits for.
#[derive(Default)]
pub struct Guest {
    scans: Vec<PendingScan>,
    /// When the chip last asked the station for a scan.
    host_scan_ms: Option<u64>,
    join: Option<PendingJoin>,
    /// Since when the station has been off the network the guest joined.
    lost_ms: Option<u64>,
    /// Whether the last scan answered listed a network, for the log.
    listed: Option<bool>,
    /// The networks and the question of the last scan the log described.
    described: (Vec<String>, String),
}

impl Guest {
    /// [`answer_scan`], a change between some networks and none logged.
    fn answer(&mut self, chip: &mut Bcm4387, sync_id: u16, view: &HostView<'_>) {
        let count = answer_scan(chip, sync_id, view);
        if self.listed.replace(count != 0) != Some(count != 0) {
            chip.note(format!(
                "WLAN scan answered with {count} networks: the host station's list has {} after \
                 {} scans, {}\n",
                view.scan.len(),
                view.scan_generation,
                match (chip.failed.is_some(), view.association.is_some()) {
                    (true, _) => "the chip fell back",
                    (false, true) => "the station is joined",
                    (false, false) => "the station is not joined",
                }
            ));
        }
    }

    /// Log what a scan asks for and the networks there are to answer it,
    /// when either changed: no name or address, only what decides whether
    /// macOS finds a network and offers to join it.
    fn describe(&mut self, chip: &mut Bcm4387, params: &[u8], scan: &[Scanned]) {
        let asked = question(params, scan);
        if self.described.1 != asked {
            chip.note(format!("WLAN scan asks for {asked}\n"));
            self.described.1 = asked;
        }
        let networks: Vec<String> = scan.iter().map(describe_network).collect();
        // The signal moves at every scan, so it alone is no change.
        let steady = |line: &String| line.split(" at ").next().map(String::from);
        if !networks
            .iter()
            .map(steady)
            .eq(self.described.0.iter().map(steady))
        {
            for (index, network) in networks.iter().take(DESCRIBED).enumerate() {
                chip.note(format!("WLAN network {}: {network}\n", index + 1));
            }
            self.described.0 = networks;
        }
    }

    /// Whether the station runs a join for the guest.
    pub(super) fn joining(&self) -> bool {
        self.join.is_some()
    }

    /// One turn: the guest's new requests, then whatever the view answers.
    pub(super) fn serve(&mut self, chip: &mut Bcm4387, view: &HostView<'_>) -> Vec<HostCommand> {
        let mut commands = Vec::new();
        let now = view.now_ms;
        while let Some(request) = chip.take_request() {
            match request {
                Request::Scan { sync_id, params } => {
                    self.describe(chip, &params, view.scan);
                    if view.scan.is_empty() {
                        self.scans.push(PendingScan {
                            sync_id,
                            asked_ms: now,
                            generation: view.scan_generation,
                        });
                    } else {
                        self.answer(chip, sync_id, view);
                    }
                    if self
                        .host_scan_ms
                        .is_none_or(|last| now >= last.saturating_add(HOST_SCAN_MS))
                    {
                        self.host_scan_ms = Some(now);
                        commands.push(HostCommand::Scan);
                    }
                }
                Request::AbortScans => {
                    for scan in self.scans.drain(..) {
                        chip.scan_aborted(scan.sync_id);
                    }
                }
                Request::Join { ssid, .. } if chip.failed.is_some() => {
                    chip.note(format!(
                        "WLAN join refused after the fallback: {} bytes of SSID\n",
                        ssid.len()
                    ));
                    chip.join_failed(JoinFailure::Refused);
                }
                Request::Join {
                    ssid, credential, ..
                } => match credential.secret() {
                    Some(secret) if !ssid.is_empty() => {
                        chip.note(format!(
                            "WLAN join asked of the host station with a {} key; the network \
                             offers {}\n",
                            credential.kind(),
                            offered(view.scan, &ssid)
                        ));
                        self.join = Some(PendingJoin {
                            ssid: ssid.clone(),
                            asked_ms: now,
                            joined: false,
                        });
                        commands.push(HostCommand::Join { ssid, secret });
                    }
                    _ => {
                        chip.note(format!(
                            "WLAN join refused: the guest gave {} for {} bytes of SSID\n",
                            if credential == Credential::Missing {
                                "no key"
                            } else {
                                "a key the station cannot use"
                            },
                            ssid.len()
                        ));
                        self.join = None;
                        chip.join_failed(JoinFailure::Refused);
                    }
                },
                Request::Disconnect => {
                    self.join = None;
                    chip.note(String::from("WLAN guest left the network\n"));
                }
            }
        }
        let (ready, waiting): (Vec<PendingScan>, Vec<PendingScan>) =
            self.scans.iter().partition(|scan| {
                view.scan_generation > scan.generation
                    || now >= scan.asked_ms.saturating_add(SCAN_WAIT_MS)
            });
        self.scans = waiting;
        for scan in ready {
            self.answer(chip, scan.sync_id, view);
        }
        self.follow_join(chip, view);
        if self.join.is_none() {
            self.follow_link(chip, view);
        } else {
            self.lost_ms = None;
        }
        commands
    }

    /// The station's outcome of the guest's join, or its timeout.
    fn follow_join(&mut self, chip: &mut Bcm4387, view: &HostView<'_>) {
        let Some(pending) = &mut self.join else {
            return;
        };
        let failure = match view.join.filter(|outcome| outcome.ssid() == pending.ssid) {
            Some(Join::Joined { .. }) => {
                pending.joined = true;
                None
            }
            Some(Join::WrongPassword { .. }) => Some(JoinFailure::Key),
            Some(Join::NotInRange { .. }) => Some(JoinFailure::NotFound),
            Some(Join::Failed { .. }) => Some(JoinFailure::Refused),
            None => None,
        };
        let associated = view
            .association
            .filter(|bss| view.carrier && bss.ssid == pending.ssid);
        if let Some(failure) = failure {
            chip.join_failed(failure);
            self.join = None;
        } else if let Some(bss) = associated.filter(|_| pending.joined) {
            chip.joined(Some(&Bss::from(bss)));
            self.join = None;
        } else if view.now_ms >= pending.asked_ms.saturating_add(JOIN_WAIT_MS) {
            chip.join_failed(JoinFailure::Timeout);
            self.join = None;
        }
    }
}

impl Guest {
    /// While the guest is joined: the station's link loss, or its move to
    /// another network, is the guest's once it has lasted
    /// [`RECONNECT_GRACE_MS`]; the station's move to another BSS of the
    /// network, after a loss or not, is a roam; and the BSS's signal follows
    /// the station's scans.
    fn follow_link(&mut self, chip: &mut Bcm4387, view: &HostView<'_>) {
        let Some((ssid, bssid)) = chip
            .dongle
            .as_ref()
            .and_then(|dongle| dongle.joined_network())
            .map(|(ssid, bssid)| (ssid.to_vec(), bssid))
        else {
            self.lost_ms = None;
            return;
        };
        match view
            .association
            .filter(|bss| view.carrier && bss.ssid == ssid)
        {
            None => {
                let since = *self.lost_ms.get_or_insert(view.now_ms);
                if view.now_ms >= since.saturating_add(RECONNECT_GRACE_MS) {
                    self.lost_ms = None;
                    chip.disconnected(0);
                }
            }
            Some(bss) => {
                if let Some(since) = self.lost_ms.take() {
                    chip.note(format!(
                        "WLAN host station back on the network after {} ms: the guest stays \
                         joined\n",
                        view.now_ms.saturating_sub(since)
                    ));
                }
                if bss.bssid.0 != bssid {
                    chip.roamed(&Bss::from(bss));
                } else {
                    chip.set_signal(i16::from(bss.signal_dbm));
                }
            }
        }
    }
}

/// The key managements the network's access points advertise in their RSN
/// elements, which is what macOS and the host station each choose from: for
/// the log, the suite types, with frame protection.
fn offered(scan: &[Scanned], ssid: &[u8]) -> String {
    let mut offers: Vec<String> = Vec::new();
    for bss in scan.iter().filter(|bss| bss.ssid == ssid) {
        let offer = match element(&bss.elements, 48) {
            Some(rsn) => rsn_offer(rsn).unwrap_or(String::from("a malformed RSN element")),
            None if bss.capabilities & 0x10 == 0 => String::from("open"),
            None => String::from("no RSN element"),
        };
        if !offers.contains(&offer) {
            offers.push(offer);
        }
    }
    match offers.is_empty() {
        true => String::from("nothing the last scan heard"),
        false => offers.join(", "),
    }
}

/// The most networks of one list the log describes.
const DESCRIBED: usize = 12;

/// The listed networks an `escan` names, by their place in the list. A name
/// is a 32-bit length and its bytes in every version of the parameters, so
/// this needs no version's layout.
fn question(params: &[u8], scan: &[Scanned]) -> String {
    let named: Vec<String> = scan
        .iter()
        .enumerate()
        .filter(|(_, bss)| !bss.ssid.is_empty())
        .filter(|(_, bss)| {
            let name = [&(bss.ssid.len() as u32).to_le_bytes()[..], &bss.ssid].concat();
            params.windows(name.len()).any(|bytes| bytes == name)
        })
        .map(|(index, _)| format!("{}", index + 1))
        .collect();
    let word = |at: usize| {
        params
            .get(at..at + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map_or(0, u32::from_le_bytes)
    };
    // `wl_scan_params` starts with the first name, or from version 2 on with
    // a version and a length before it; its counts are then 4 bytes further.
    // Only numbers are said: the words after a length are the name itself.
    let (length, counts) = match word(8) {
        length @ 0..=32 => (length, word(68)),
        _ => (word(12).min(33), word(76)),
    };
    format!(
        "{}: a first name of {length} bytes, {} more names, {} channels, version {}",
        match named.is_empty() {
            true => String::from("no listed network by name"),
            false => format!("listed network {} by name", named.join(", ")),
        },
        counts >> 16,
        counts & 0xffff,
        word(0)
    )
}

/// One listed network for the log, without its name and address.
fn describe_network(bss: &Scanned) -> String {
    let security = match element(&bss.elements, 48) {
        Some(rsn) => rsn_offer(rsn).unwrap_or(String::from("a malformed RSN element")),
        None if bss.capabilities & 0x10 == 0 => String::from("open"),
        None => String::from("no RSN element"),
    };
    // Apple's OUI, which an iPhone's Personal Hotspot names itself with.
    let apple = vendor_element(&bss.elements, [0x00, 0x17, 0xf2]);
    format!(
        "{:?} channel {}, {security}, {} bytes of elements{} at {} dBm",
        bss.band,
        bss.channel,
        bss.elements.len(),
        if apple { ", an Apple element" } else { "" },
        bss.signal_dbm
    )
}

/// Whether a vendor element of `oui` is among `elements`.
fn vendor_element(mut elements: &[u8], oui: [u8; 3]) -> bool {
    while let [kind, length, rest @ ..] = elements {
        let Some(value) = rest.get(..usize::from(*length)) else {
            return false;
        };
        if *kind == 221 && value.starts_with(&oui) {
            return true;
        }
        elements = &rest[value.len()..];
    }
    false
}

/// The contents of the first element `id`.
fn element(mut elements: &[u8], id: u8) -> Option<&[u8]> {
    while let [kind, length, rest @ ..] = elements {
        let value = rest.get(..usize::from(*length))?;
        if *kind == id {
            return Some(value);
        }
        elements = &rest[value.len()..];
    }
    None
}

fn rsn_offer(rsn: &[u8]) -> Option<String> {
    // The version and group cipher, then two counted lists of suites.
    let count = |at: usize| {
        Some(usize::from(u16::from_le_bytes([
            *rsn.get(at)?,
            *rsn.get(at + 1)?,
        ])))
    };
    let akms = 8 + 4 * count(6)?;
    let end = akms + 2 + 4 * count(akms)?;
    let types: Vec<String> = rsn
        .get(akms + 2..end)?
        .chunks(4)
        .map(|suite| match suite {
            [0x00, 0x0f, 0xac, 1 | 5] => String::from("802.1X"),
            [0x00, 0x0f, 0xac, 2] => String::from("PSK"),
            [0x00, 0x0f, 0xac, 6] => String::from("PSK-SHA256"),
            [0x00, 0x0f, 0xac, 8] => String::from("SAE"),
            [0x00, 0x0f, 0xac, 18] => String::from("OWE"),
            [.., kind] => format!("type {kind}"),
            [] => String::new(),
        })
        .collect();
    let protection = match rsn.get(end).map_or(0, |low| low & 0xc0) {
        0x80 => "optional",
        0xc0 => "required",
        _ => "off",
    };
    Some(format!(
        "{} (frame protection {protection})",
        types.join("+")
    ))
}

/// Answer scan `sync_id` with the station's list, the BSS it is joined to
/// among them; with no network after the fallback. How many it listed.
fn answer_scan(chip: &mut Bcm4387, sync_id: u16, view: &HostView<'_>) -> usize {
    if chip.failed.is_some() {
        chip.scan_done(sync_id);
        return 0;
    }
    let mut count = view.scan.len();
    for heard in view.scan {
        chip.scan_result(sync_id, &Bss::from(heard));
    }
    if let Some(joined) = view.association
        && !view.scan.iter().any(|heard| heard.bssid == joined.bssid)
    {
        chip.scan_result(sync_id, &Bss::from(joined));
        count += 1;
    }
    chip.scan_done(sync_id);
    count
}
