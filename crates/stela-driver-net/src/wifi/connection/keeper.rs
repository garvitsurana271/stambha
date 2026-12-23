// SPDX-License-Identifier: GPL-2.0-only
// Adapted from pinned Linux net/mac80211/mlme.c; full source notices in
// NOTICE. The connection policy follows wpa_supplicant's behavior.
//! One station kept connected to the configured network, as wpa_supplicant
//! and mac80211 keep one, over any vendor's [`Radio`]: a scan of every band,
//! 6 GHz last as cfg80211 splits it, the strongest BSS of the network whose
//! security the station supports, open-system or SAE authentication and
//! association on mac80211's channel and mode, with an AP MLD's setup link and
//! one more link when the NIC supports MLO, the 4-way and group key handshakes,
//! their keys and the controlled port. A lost or failed connection scans again
//! after wpa_supplicant's delays.
use crate::{
    Clock, Link, LinkError, Mac,
    wifi::{
        Band, Channel,
        connection::{
            self, Request,
            mode::{self, Channels},
            security::{self, Security},
        },
        network::{Network, Secret},
        regulatory::PowerType,
        sae::{self, Derivation, Exchange},
        scan::{self, result::Bss},
        security::{KeyIdentity, PacketNumber, ReplaySeed},
        station::{
            Join, NativeBssObservation, PortPolicy, Station,
            external::{self, Received},
            multi_link::{self as mlo, Affiliation, Mld, Setup},
            operations::Operations,
            phy::{Capabilities, McsMaps, Mode, Role},
            wire::{
                AssociationRequest,
                multi_link::{Basic, affiliated},
                six_ghz::Selection,
            },
        },
        supplicant::{self, Akm, EAPOL, IntegrityKey, MultiLink, Step, Supplicant},
    },
};
use alloc::{boxed::Box, collections::VecDeque, format, string::String, sync::Arc, vec, vec::Vec};
use core::fmt::Display;
use stela_driver_base::entropy::Entropy;
use zeroize::Zeroizing;

/// Where the radio's own association and scan machinery stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// No scan or peer: a scan or a join may begin.
    Idle,
    /// A scan finished; it waits to be retired.
    Scanned,
    /// The AP accepted the association: it waits to be configured.
    Admitted,
    /// A departure finished; its peer waits to be retired.
    NeedsDrain,
    /// Anything between those.
    Busy,
    /// The radio gave up on its hardware: only [`Radio::recover`] can bring
    /// the link back, and nothing does on a radio that cannot recover.
    Lost,
}

/// What the radio reported since the keeper last looked.
pub enum Event {
    /// An EAPOL frame from the AP, as an Ethernet frame.
    Eapol(Vec<u8>),
    /// An SAE frame from the AP.
    Sae(Box<Received>),
    /// The SAE exchange ended without success.
    SaeEnded(String),
    /// An operation the radio declines, which the link reports once.
    Unsupported(&'static str),
    /// A line the link reports once, as the radio's notice.
    Notice(String),
    /// The AP or the firmware ended the association.
    ConnectionLost,
    /// The firmware went with all it held, and the radio may be booting it
    /// again.
    FirmwareLost,
    /// A TKIP frame failed its Michael MIC, `cfg80211_michael_mic_failure`.
    MichaelFailure { pairwise: bool },
}

/// What the NIC offers on a band.
pub struct Advertisement {
    pub capabilities: Capabilities,
    /// The capability elements an association request carries.
    pub elements: Vec<u8>,
    /// The NIC's HE MCS maps at 80, 160 and 80+80 MHz.
    pub he_source_maps: [McsMaps; 3],
    /// Whether the NIC reports MLO, when it does report it.
    pub multi_link: Option<bool>,
}

/// The chosen AP as a station profile describes it.
#[derive(Clone, Copy, Debug)]
pub struct Peer {
    pub bssid: Mac,
    pub channel: Channel,
    pub basic_rates: u16,
    pub supported_rates: u16,
    pub beacon_interval: u16,
    pub dtim_period: u8,
    pub slot_time: u16,
}

/// One vendor's station: its firmware's scans, joins, keys and frames.
pub trait Radio: Link {
    /// A BSS the radio observed.
    type Handle: Copy;
    /// What the vendor's join needs beside the [`Join`].
    type Profile;
    /// The protected-management transport of an installed IGTK.
    type Management;
    type Error: Display;

    /// The name the keeper's reports carry.
    const NAME: &'static str;
    /// mac80211's `hw.conf.listen_interval` for this driver.
    const LISTEN_INTERVAL: u16;
    /// Whether a join under SAE may resume a cached PMKSA by open-system
    /// authentication and its PMKID, as wpa_supplicant's SME does, instead
    /// of running the whole exchange again. A radio whose joins are proven
    /// on hardware only through the whole exchange keeps to it.
    const RESUMES_PMKSA: bool = true;
    /// Whether the keeper's failures reach the link's user as
    /// [`Link::receive`]'s errors, the latest one once, instead of as
    /// diagnostics ([`Link::take_diagnostic`]): the contract a radio whose
    /// boot handling is proven on it keeps.
    const FAILS_THROUGH_RECEIVE: bool = false;
    /// Whether an established link that ends is sought at once on the channel
    /// it was on, ahead of every other, and its first few refusals wait
    /// [`RETURN_US`] instead of wpa_supplicant's `wpas_auth_failed` delay,
    /// which is for a network that never let the station in.
    const RETURNS_AT_ONCE: bool = false;

    /// Whether `error` only asks to try again once queued frames drain.
    fn deferred(error: &Self::Error) -> bool;

    /// Service the radio.
    fn service(&mut self) -> Result<(), Self::Error>;

    /// Whether [`Self::recover`] can bring the radio back once it is
    /// [`Stage::Lost`].
    fn recoverable(&self) -> bool {
        false
    }

    /// One step of resetting the lost radio's hardware and bringing it back
    /// to [`Stage::Idle`] with the same station address, as Linux's chip
    /// reset work does (`mt7925_mac_reset_work`, iwlwifi's firmware restart,
    /// rtw88's firmware crash recovery). Everything the radio held before is
    /// gone; the keeper joins again once a step returns
    /// [`Recovery::Done`].
    ///
    /// One call returns within [`RECOVERY_STEP_US`]: it does one bounded
    /// slice of the bring-up, such as one reset wait, one batch of firmware
    /// chunks or one command, and returns [`Recovery::Pending`] until the
    /// bring-up is complete. The keeper calls it again on its next poll. The
    /// radio bounds the whole attempt as Linux bounds each of its waits and
    /// returns an error once it fails, saying why; the next attempt starts
    /// over from the reset.
    fn recover(&mut self) -> Result<Recovery, String> {
        Err(format!("{}: cannot recover", Self::NAME))
    }
    fn take_event(&mut self) -> Option<Event>;
    fn stage(&self) -> Stage;
    fn station(&self) -> &Station;
    /// The radio's transmit state, for a join that went unanswered.
    fn transmit_detail(&self) -> String {
        String::new()
    }
    /// How the join that just failed ended, as the radio saw it, for the
    /// keeper's failure line; empty when the radio cannot tell. A radio that
    /// resets itself before the next join because of it says so here.
    fn join_ended(&mut self) -> String {
        String::new()
    }

    /// The channels of `band` that may transmit, with their rule flags.
    fn channels(&self, band: Band) -> Vec<(Channel, u32)>;
    fn probes(&self, channel: Channel) -> bool;
    /// The Supported Channels of `band`, which a spectrum-managed request names.
    fn supported_channels(&self, band: Band) -> &'static [u8];
    /// Whether a multi-link association may use a 6 GHz link.
    fn six_ghz_links(&self) -> bool {
        false
    }
    /// `eml_capabilities` of `struct wiphy_iftype_ext_capab`.
    fn eml_capabilities(&self) -> u16 {
        0
    }
    /// The country's power limit at `frequency_mhz`.
    fn regulated_power_dbm(&self, frequency_mhz: u16) -> i32;
    fn advertisement(&self, band: Band) -> Result<Advertisement, Self::Error>;
    fn profile(&self, peer: Peer) -> Result<Self::Profile, Self::Error>;

    fn begin_scan(&mut self, request: scan::Request, budget_us: u64) -> Result<(), Self::Error>;
    /// # Safety
    /// The scan's completion was its last user, and the radio is polled with
    /// its interrupts masked.
    unsafe fn retire_scan(&mut self) -> Result<(), Self::Error>;
    fn six_ghz_scan(
        &self,
        request: &scan::Request,
        options: scan::six_ghz::Options,
    ) -> Result<Option<scan::Request>, Self::Error>;
    fn bss(&self) -> Vec<(Self::Handle, &Bss)>;
    fn observation(&self, handle: Self::Handle) -> Result<Arc<NativeBssObservation>, Self::Error>;
    /// Whether the BSS was heard at `at` or later, for a radio that
    /// [`Self::RETURNS_AT_ONCE`].
    fn heard_since(&self, _: Self::Handle, _: u64) -> bool {
        true
    }

    fn join(
        &mut self,
        handle: Self::Handle,
        join: Join,
        profile: Self::Profile,
    ) -> Result<(), Self::Error>;
    fn begin_external_authentication(
        &mut self,
        handle: Self::Handle,
        profile: Self::Profile,
        multi_link: Option<Affiliation>,
        budget_us: u64,
    ) -> Result<Arc<external::Session>, Self::Error>;
    fn begin_six_ghz_external_authentication(
        &mut self,
        handle: Self::Handle,
        selection: Selection,
        profile: Self::Profile,
        multi_link: Option<Affiliation>,
        budget_us: u64,
    ) -> Result<Arc<external::Session>, Self::Error>;
    fn transmit_external_authentication(
        &mut self,
        session: &external::Session,
        frame: external::Frame<'_>,
    ) -> Result<(), Self::Error>;
    fn associate_external(
        &mut self,
        session: &external::Session,
        handle: Self::Handle,
        join: Join,
    ) -> Result<(), Self::Error>;
    fn configure(&mut self) -> Result<(), Self::Error>;

    fn send_control(
        &mut self,
        ethernet: &[u8],
        key: Option<KeyIdentity>,
    ) -> Result<(), Self::Error>;
    fn install_key(
        &mut self,
        pairwise: bool,
        index: u8,
        material: &[u8],
        receive: ReplaySeed,
    ) -> Result<KeyIdentity, Self::Error>;
    fn install_link_key(
        &mut self,
        link_id: u8,
        index: u8,
        material: &[u8],
        receive: ReplaySeed,
    ) -> Result<(), Self::Error>;
    /// Keep link `link_id`'s IGTK: whether the radio can.
    ///
    /// # Safety
    /// As install_management_key, including peer retirement before replacing a
    /// live index and independent old hardware/RX/IRQ/work/key-user drainage.
    unsafe fn install_link_management_key(
        &mut self,
        _link_id: u8,
        _index: u8,
        _material: &[u8],
        _receive: PacketNumber,
    ) -> Result<bool, Self::Error> {
        Ok(false)
    }
    /// # Safety
    /// The association's authenticated handshake gave the key, and the radio
    /// is polled with its interrupts masked, so no earlier key user remains.
    unsafe fn install_management_key(
        &mut self,
        epoch: u64,
        index: u8,
        material: &[u8],
        receive: PacketNumber,
    ) -> Result<Self::Management, Self::Error>;
    /// # Safety
    /// As for [`Radio::install_management_key`].
    unsafe fn rotate_management_key(
        &mut self,
        session: &Self::Management,
        index: u8,
        material: &[u8],
        receive: PacketNumber,
    ) -> Result<Self::Management, Self::Error>;
    fn authorize_port(&mut self, epoch: u64) -> Result<(), Self::Error>;
    fn deauthenticate(&mut self, reason: u16) -> Result<(), Self::Error>;
    /// # Safety
    /// The departure's removal event was its last user, and the radio is
    /// polled with its interrupts masked.
    unsafe fn retire_peer(&mut self) -> Result<(), Self::Error>;
}

/// Where one [`Radio::recover`] step left the recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    /// More steps follow, on the next polls.
    Pending,
    /// The radio is back at [`Stage::Idle`].
    Done,
}

/// The longest one [`Radio::recover`] step may hold a poll: one runtime
/// command at its bound, with room for the register accesses around it.
pub const RECOVERY_STEP_US: u64 = RUNTIME_COMMAND_TIMEOUT_US + 10_000;

/// `mt7925_mac_reset_work`'s ten chip reset attempts.
pub const RECOVERY_ATTEMPTS: u32 = 10;

/// The pause after a failed chip reset attempt, so that a radio that keeps
/// failing still lets its caller run.
const RECOVERY_RETRY_US: u64 = 1_000_000;

/// The longest a scan may run.
const SCAN_BUDGET_US: u64 = 30_000_000;
/// wpa_supplicant's `dot11RSNAConfigPMKLifetime`: 12 hours.
const PMK_LIFETIME_US: u64 = 43_200_000_000;
/// How many PMKSAs the station keeps, as `pmksa_cache_add` caps its list.
const PMKSA_ENTRIES: usize = 32;
/// The longest one firmware command may hold a station poll. Firmware
/// answers most commands in a few milliseconds, but an MT7922 join command
/// takes up to about 45 ms and some take longer, so a bound of 50 ms lost
/// the radio on a join about one boot in three. Polls run from guest exits,
/// which must end well inside the platform's exit bound (about 0.5 s), so a
/// hung firmware costs the radio, never the machine. Every driver's runtime
/// commands use this bound and report a command past it as a timeout, which
/// loses the radio through `Stage::Lost`. Boot-time attach keeps its own
/// longer waits.
pub const RUNTIME_COMMAND_TIMEOUT_US: u64 = 200_000;
/// How many times a scan's chosen BSS, known by its probe response alone, is
/// listened for on its channel before the join goes ahead without its beacon.
const BEACON_LISTENS: u8 = 4;
/// wpa_supplicant's default `scan_interval` after a scan finds nothing.
const SCAN_INTERVAL_US: u64 = 5_000_000;
/// The delay before reconnecting once the AP drops the association.
const RECONNECT_US: u64 = 100_000;
/// How often the joined BSS is looked at anew ([`Keeper::refresh`]).
const REFRESH_US: u64 = 1_000_000;
/// The attempts [`Radio::RETURNS_AT_ONCE`] speaks of, and the wait after each.
const RETURNS: u8 = 3;
const RETURN_US: u64 = 500_000;
/// The scans of the lost link's channel alone before one of every channel,
/// and the pause between them.
const SEEKS: u8 = 12;
const SEEK_US: u64 = 250_000;
/// An AP that sent no key this long after association, where hostapd sends
/// its first at once and again each second, is asked anew.
const FIRST_KEY_US: u64 = 3_000_000;
/// And one silent this long amid the handshake dropped the station's answer:
/// hostapd repeats a message it still waits on each second.
const NEXT_KEY_US: u64 = 4_000_000;
/// wpa_supplicant's 10 s authentication timeout around the handshake.
const HANDSHAKE_TIMEOUT_US: u64 = 10_000_000;
/// How long a MediaTek join may wait for the AP's association answer.
const JOIN_TIMEOUT_US: u64 = 10_000_000;
/// How long a station may take from its start to carrier: one whole scan,
/// then authentication and association, then the 4-way handshake within
/// its timeout. A wired PHY's wait would end before the scan does.
pub const CARRIER_WAIT_US: u64 = SCAN_BUDGET_US + 5_000_000 + HANDSHAKE_TIMEOUT_US;
/// The longest an SAE exchange may take, its commits, anti-clogging retry
/// and confirms included: the same 10 s wpa_supplicant allows.
const SAE_BUDGET_US: u64 = 10_000_000;
/// WLAN_REASON_DEAUTH_LEAVING, which `wpa_supplicant_timeout` sends.
const LEAVING: u16 = 3;
/// The shortest gap between two scans a guest's requests start
/// ([`Link::request_scan`]): macOS's menu asks every few seconds while open,
/// and each scan takes the radio off its channel.
pub const GUEST_SCAN_INTERVAL_US: u64 = 10_000_000;
/// How often a station with no network to join scans by itself
/// ([`Network::scan_only`]), so a guest's list stays fresh.
const IDLE_SCAN_US: u64 = 30_000_000;

/// wpa_supplicant's `wpas_auth_failed` delay after `failures` consecutive
/// failed connections.
pub(crate) fn failure_delay_us(failures: u32) -> u64 {
    let seconds = match failures {
        51.. => 300,
        11.. => 120,
        6.. => 90,
        4.. => 60,
        3 => 30,
        2 => 20,
        _ => 10,
    };
    seconds * 1_000_000
}

/// Whether a usable BSS of candidate `a` (its index among the keeper's
/// candidates, the preferred network at 0, and its signal in dBm) beats one
/// of candidate `b`: the preferred network beats every alternate, whatever
/// the signals; otherwise, among BSSes of alternates or of one network, the
/// stronger signal wins, the earlier BSS on a tie.
pub(crate) fn outranks(a: (usize, i8), b: (usize, i8)) -> bool {
    match (a.0 == 0, b.0 == 0) {
        (true, false) => true,
        (false, true) => false,
        _ => a.1 > b.1,
    }
}

/// What 5 GHz is worth over 2.4 GHz to an access point heard well on both,
/// in dB: with its channels of 80 MHz `wpa_scan_result_compar` ranks it first
/// by throughput wherever the signal carries its fast rates.
fn advantage(band: Band, signal_dbm: i8) -> i8 {
    if band == Band::Ghz5 && signal_dbm >= -67 {
        40
    } else {
        0
    }
}

/// Whether `bss` protects its frames: privacy, an RSN element or a WPA
/// element, any of which keeps an open network's station out.
fn protected(bss: &Bss) -> bool {
    let wpa = {
        let mut rest = &bss.elements[..];
        let mut found = false;
        while let [id, length, tail @ ..] = rest {
            let Some((body, next)) = tail.split_at_checked(usize::from(*length)) else {
                break;
            };
            found |= *id == 221 && body.starts_with(&[0x00, 0x50, 0xf2, 1]);
            rest = next;
        }
        found
    };
    bss.capabilities & connection::PRIVACY != 0
        || security::rsn_element(&bss.elements).is_some()
        || wpa
}

/// `cfg80211_6ghz_power_type_valid`: whether a client may use the 6 GHz
/// `bss` under the flags its channel has among `channels`.
fn power_type_usable(bss: &Bss, channels: &[(Channel, u32)]) -> bool {
    let info = Operations::parse(&bss.elements)
        .ok()
        .and_then(|operations| operations.he?.six_ghz)
        .map(|six| (six[1] & 0x78) >> 3);
    let flags = channels
        .iter()
        .find(|&&(channel, _)| channel == bss.channel)
        .map(|&(_, flags)| flags);
    info.zip(flags)
        .is_some_and(|(info, flags)| PowerType::usable(info, flags))
}

/// The AP MLD `bss` is a link of, as its Basic Multi-Link element names it:
/// the AP MLD's address and the link's ID.
fn ap_mld(bss: &Bss) -> Option<(Mac, u8)> {
    let basic = Basic::find(&bss.elements).ok()??;
    Some((basic.address, basic.link_id?))
}

/// `mt76_select_links` beside the setup link `bss` of the AP MLD `ap`: the
/// first link by ID that the RNR of `bss` reports on another band, whose AP
/// `observed` holds as that link of the same AP MLD and `usable` takes.
fn other_link<'a, H: Copy>(
    bss: &Bss,
    ap: Mac,
    observed: &[(H, &'a Bss)],
    usable: impl Fn(&Bss) -> bool,
) -> Option<(u8, H, &'a Bss)> {
    let mut reported = affiliated(&bss.elements).ok()?;
    reported.sort_by_key(|link| link.link_id);
    reported.into_iter().find_map(|link| {
        observed
            .iter()
            .find(|(_, other)| {
                other.bssid == link.bssid
                    && other.channel.number == u16::from(link.channel)
                    && other.channel.band != bss.channel.band
                    && ap_mld(other) == Some((ap, link.link_id))
                    && usable(other)
            })
            .map(|&(handle, other)| (link.link_id, handle, other))
    })
}

/// The whole element `id` with `body`.
fn element(id: u8, body: &[u8]) -> Vec<u8> {
    let mut element = vec![id, body.len() as u8];
    element.extend_from_slice(body);
    element
}

/// Link `link_id` of an AP MLD association's handshakes, the station at
/// `local` and the AP of `bss`, as wpa_supplicant keeps it in `sm->mlo`.
fn keyed_link(link_id: u8, local: Mac, bss: &Bss) -> supplicant::Link {
    supplicant::Link {
        link_id,
        local,
        ap: bss.bssid,
        rsn: element(48, security::rsn_element(&bss.elements).unwrap_or_default()),
        rsnxe: connection::find(&bss.elements, 244).map(|body| element(244, body)),
        accepted: false,
    }
}

/// The handshake of an association with `bss` under `security` and `pmk`,
/// whose request carried `rsnxe`.
fn candidate(
    bss: &Bss,
    security: Security,
    pmk: Zeroizing<[u8; 32]>,
    rsnxe: Option<&[u8]>,
) -> Candidate {
    cached_candidate(bss, security, pmk, rsnxe, None)
}

/// The candidate of an open network's BSS: no keys and no handshake.
fn open_candidate(bss: &Bss) -> Candidate {
    Candidate {
        bssid: bss.bssid,
        security: None,
        pmk: Zeroizing::new([0; 32]),
        own_rsn: Vec::new(),
        peer_rsn: Vec::new(),
        links: None,
    }
}

/// The candidate of an association that names `pmkid`, whose 4-way
/// handshake repeats the request's RSN element and RSNXE: an authenticator
/// drops a message 2 without the RSNXE its request had (`wpa_receive`).
fn cached_candidate(
    bss: &Bss,
    security: Security,
    pmk: Zeroizing<[u8; 32]>,
    rsnxe: Option<&[u8]>,
    pmkid: Option<[u8; 16]>,
) -> Candidate {
    let mut own_rsn = security.element_with(pmkid);
    own_rsn.extend_from_slice(rsnxe.unwrap_or_default());
    Candidate {
        bssid: bss.bssid,
        security: Some(security),
        pmk,
        own_rsn,
        peer_rsn: element(48, security::rsn_element(&bss.elements).unwrap_or_default()),
        links: None,
    }
}

/// A PMKSA cache entry: the PMK and PMKID an SAE exchange with `bssid`
/// gave, until `expires`.
struct Pmksa {
    bssid: Mac,
    pmk: Zeroizing<[u8; 32]>,
    pmkid: [u8; 16],
    /// Whether the exchange was hash-to-element, so a resumed association
    /// carries the same RSNXE.
    h2e: bool,
    expires: u64,
}

/// The chosen BSS of the network.
struct Candidate {
    /// The authenticator: the BSS, or the AP MLD of a multi-link
    /// association.
    bssid: Mac,
    /// The association's suites; none for an open network.
    security: Option<Security>,
    /// The PMK the 4-way handshake proves: the passphrase's or the PSK, or
    /// the SAE exchange's.
    pmk: Zeroizing<[u8; 32]>,
    /// The station's whole RSN element, then its request's RSNXE.
    own_rsn: Vec<u8>,
    /// The AP's whole RSN element.
    peer_rsn: Vec<u8>,
    /// The links of a multi-link association.
    links: Option<MultiLink>,
}

/// The links of an AP MLD association, as `ieee80211_mgd_assoc` requests
/// them.
struct Links<H> {
    /// The setup link, which the SAE exchange and association run on.
    affiliation: Affiliation,
    /// The other link requested, on another band.
    other: Option<OtherLink<H>>,
}

/// Another link of an AP MLD association.
struct OtherLink<H> {
    link_id: u8,
    /// The station's random address on the link.
    local: Mac,
    handle: H,
    bss: Bss,
}

/// An SAE exchange with the chosen BSS, before its association.
struct Authenticating<H> {
    handle: H,
    bss: Bss,
    security: Security,
    session: Arc<external::Session>,
    /// The password element's derivation, a bounded share per poll, until
    /// the exchange's first commit goes out.
    deriving: Option<sae::Deriving>,
    exchange: Option<Exchange>,
    /// Whether the exchange derives its element by hash-to-element.
    h2e: bool,
    /// The AP MLD links the association requests.
    links: Option<Links<H>>,
}

enum State<H, M> {
    /// Scan once `at` passes.
    Waiting {
        at: u64,
    },
    /// A scan part runs; the parts after it follow in order.
    Scanning(Vec<scan::Request>),
    Authenticating(Box<Authenticating<H>>),
    Joining(Box<Candidate>),
    Handshake {
        supplicant: Box<Supplicant>,
        bssid: Mac,
        deadline: u64,
        /// Message 3 failed its MIC: the passphrase may be wrong.
        mic_failed: bool,
        /// The pairwise key message 3 installed.
        ptk: Option<KeyIdentity>,
        /// Message 3's IGTK until the link has drained the frames before it.
        integrity: Option<IntegrityKey>,
        /// Secondary-link IGTKs waiting for earlier frames and key users.
        link_integrity: Vec<(u8, IntegrityKey)>,
        /// The protected-management transport of the IGTK message 3 gave.
        management: Option<M>,
    },
    Connected {
        supplicant: Box<Supplicant>,
        bssid: Mac,
        ptk: KeyIdentity,
        management: Option<M>,
        /// A rekeyed IGTK the link had no room to rotate in yet.
        integrity: Option<IntegrityKey>,
        /// Secondary-link IGTKs waiting for earlier frames and key users.
        link_integrity: Vec<(u8, IntegrityKey)>,
    },
    /// Associated with an open network's BSS: its port is open with no keys.
    Open,
    /// Leave the association, then scan once `at` passes.
    Leaving {
        at: u64,
    },
}

/// How many diagnostics wait at most, and how many are remembered so
/// that each is queued once.
const MAX_NOTICES: usize = 32;

/// `WLAN_REASON_MICHAEL_MIC_FAILURE`.
const MICHAEL_FAILURE: u16 = 14;
/// How near two Michael failures start countermeasures, and how long they last.
const COUNTERMEASURES_US: u64 = 60_000_000;

/// A radio kept connected to one network.
pub struct Keeper<R: Radio> {
    link: R,
    /// The network joined or being joined, one of `candidates`, and its PMK.
    network: Network,
    pmk: Zeroizing<[u8; 32]>,
    /// The preferred network first, then each alternate, with its PMK
    /// derived once: [`Keeper::choose`] picks among them at every scan.
    candidates: Vec<(Network, Zeroizing<[u8; 32]>)>,
    entropy: Arc<dyn Entropy>,
    clock: Clock,
    state: State<R::Handle, R::Management>,
    /// wpa_supplicant's `auth_failures` for the network.
    failures: u32,
    /// The attempts left at returning to a link that ended.
    returns: u8,
    /// The channel of the link that ended, and the scans left to give it
    /// alone.
    ended_on: Option<Channel>,
    seeks: u8,
    /// The BSS of the running attempt, and the one that last failed, which
    /// stands behind the network's others as wpa_supplicant's
    /// `bssid_ignore` has it.
    tried: Option<Mac>,
    avoided: Option<Mac>,
    /// When the latest scan began, if it was one of those: only what it heard
    /// is there to return to.
    narrow: Option<u64>,
    /// The latest failure, which `receive` reports once, for a radio that
    /// [`Radio::FAILS_THROUGH_RECEIVE`]; such a radio queues no notices.
    failure: Option<String>,
    reported: Option<String>,
    /// Diagnostics not taken yet, each message once.
    notices: VecDeque<String>,
    /// Every message queued so far, so that each is queued once.
    noticed: Vec<String>,
    /// The radio's latest error, the reason if it is lost.
    last_error: Option<String>,
    /// The stage last named in a notice, so each change of stage is logged.
    named_stage: &'static str,
    /// When the keeper entered the stage `named_stage` names.
    stage_since: u64,
    /// The `stage_since` a departure stuck for 10 s was named at, so that it
    /// is named once though its counters go on.
    leaving_named: Option<u64>,
    /// When the running chip reset attempt started, and whether a slow one
    /// was named (MediaTek bring-up).
    recovery_since: Option<u64>,
    recovery_slow_noted: bool,
    /// Why the radio stopped for good; the keeper no longer retries.
    lost: Option<String>,
    /// wpa_supplicant's PMKSA cache: an SAE exchange's PMK and PMKID per AP.
    pmksa: Vec<Pmksa>,
    /// The AP whose cached PMKSA the current association resumes; the entry
    /// goes if the association or its handshake fails.
    resuming: Option<Mac>,
    /// Recovery attempts that failed since the radio was lost.
    recovery_failures: u32,
    /// What made the radio need its first chip reset, kept for the lost
    /// message: later failures replace a diagnostic a receive has not read.
    first_cause: Option<String>,
    /// When the next recovery attempt may start.
    recover_at: u64,
    /// The handshake's frames, for the notice of one that times out.
    eapol_seen: EapolSeen,
    /// wpa_supplicant's `last_michael_mic_error`.
    michael_failed: Option<u64>,
    /// The last scan missed the network, so the next asks for it by name.
    directed: bool,
    /// The slowest of the keeper's own steps since [`Link::slowest_step`]
    /// last took it, and its µs: what a service turn that ran long spent
    /// its time on.
    slowest: Option<(&'static str, u64)>,
    /// The join's outcome [`Link::take_join`] has not given yet, and the
    /// last one given, so each change is given once.
    join: Option<crate::Join>,
    joined: Option<crate::Join>,
    /// What the latest scan heard ([`Link::scan_results`]), and how many
    /// scans have completed.
    scanned: Vec<crate::Scanned>,
    scans: u64,
    /// When a guest's request last cut a wait short for a scan
    /// ([`GUEST_SCAN_INTERVAL_US`]).
    scan_requested: Option<u64>,
    /// The end of the wait a guest's scan cut short: the scan does not join
    /// before it, so a failure's delay still holds.
    hold_until: Option<u64>,
    /// The BSS chosen for the association, as the scan heard it
    /// ([`Link::association`]), and when it was last looked at since.
    chosen: Option<crate::Scanned>,
    refreshed: u64,
    /// A network a guest asked to join ([`Link::join_network`]) until its
    /// first outcome: one that fails gives the preferred place back.
    trial: Option<Trial>,
    /// The network whose last SAE attempt failed: the next join of a
    /// transition network takes its WPA2 side, and the one after SAE again.
    sae_failed: Option<Vec<u8>>,
    /// How many listens for the chosen BSS's beacon followed the last scan
    /// ([`Keeper::choose`]).
    listens: u8,
    /// Nothing is joined for now ([`Link::hold_joins`]).
    held: bool,
}

/// A handshake's EAPOL frames, which tell a silent AP or a deaf radio from a
/// wrong password.
#[derive(Default)]
struct EapolSeen {
    /// Frames that came before the association was configured.
    early: u32,
    heard: u32,
    answered: u32,
    refused: Option<supplicant::Error>,
    /// When the last one came.
    last: u64,
}

/// A network the keeper may join and its PMK.
type Saved = (Network, Zeroizing<[u8; 32]>);

/// A guest's join on trial: its network's name, and the candidate it
/// replaced, at its place, to restore when the join fails.
struct Trial {
    ssid: Vec<u8>,
    replaced: Option<(usize, Saved)>,
    /// Its first attempt came to nothing and the second runs: the guest
    /// gives a join one wait, in which a scan that missed a beacon or an AP
    /// that missed a frame is tried once more, at once.
    retried: bool,
}

impl crate::Scanned {
    /// What `bss` gives a guest's list; none for a BSS that hides its name.
    pub fn of(bss: &Bss) -> Option<Self> {
        if bss.hides_ssid() {
            return None;
        }
        Some(Self {
            bssid: bss.bssid,
            ssid: bss.ssid.clone()?,
            band: bss.channel.band,
            channel: bss.channel.number,
            signal_dbm: bss.signal_dbm.or(bss.observed.signal_dbm).unwrap_or(-90),
            capabilities: bss.capabilities,
            beacon_interval: bss.beacon_interval,
            elements: bss.elements.clone(),
        })
    }
}

impl<R: Radio> Keeper<R> {
    /// Keep `link` connected to `network`; `entropy` gives each handshake's
    /// SNonce.
    /// A [`Network::scan_only`] network gives a keeper that only scans until
    /// a guest asks it to join one.
    pub fn keep(link: R, network: Network, entropy: Arc<dyn Entropy>, clock: Clock) -> Self {
        let pmk = network.secret.pmk(&network.ssid);
        let preferred = Network {
            alternates: Vec::new(),
            ..network.clone()
        };
        let mut candidates = Vec::new();
        if !network.ssid.is_empty() {
            candidates.push((preferred.clone(), pmk.clone()));
        }
        for alternate in &network.alternates {
            if candidates
                .iter()
                .any(|(saved, _)| saved.ssid == alternate.ssid)
            {
                continue;
            }
            candidates.push((
                Network {
                    ssid: alternate.ssid.clone(),
                    secret: alternate.secret.clone(),
                    country: network.country,
                    alternates: Vec::new(),
                },
                alternate.secret.pmk(&alternate.ssid),
            ));
        }
        let (network, pmk) = candidates
            .first()
            .map_or((preferred, pmk), |(network, pmk)| {
                (network.clone(), pmk.clone())
            });
        Self {
            link,
            network,
            pmk,
            candidates,
            entropy,
            clock,
            state: State::Waiting { at: 0 },
            failures: 0,
            returns: 0,
            ended_on: None,
            seeks: 0,
            tried: None,
            avoided: None,
            narrow: None,
            failure: None,
            reported: None,
            notices: VecDeque::new(),
            noticed: Vec::new(),
            last_error: None,
            named_stage: "",
            stage_since: 0,
            leaving_named: None,
            recovery_since: None,
            recovery_slow_noted: false,
            lost: None,
            pmksa: Vec::new(),
            resuming: None,
            recovery_failures: 0,
            first_cause: None,
            recover_at: 0,
            eapol_seen: EapolSeen::default(),
            michael_failed: None,
            directed: false,
            slowest: None,
            join: None,
            joined: None,
            scanned: Vec::new(),
            scans: 0,
            scan_requested: None,
            hold_until: None,
            chosen: None,
            refreshed: 0,
            trial: None,
            sae_failed: None,
            listens: 0,
            held: false,
        }
    }

    /// `f`, timed on the keeper's clock as `step` for [`Link::slowest_step`].
    fn timed<T>(&mut self, step: &'static str, f: impl FnOnce(&mut Self) -> T) -> T {
        let start = self.clock.now_us();
        let result = f(self);
        let took = self.clock.now_us().saturating_sub(start);
        if self.slowest.is_none_or(|(_, longest)| took > longest) {
            self.slowest = Some((step, took));
        }
        result
    }

    /// What [`Self::advance`] would do from the state it finds, named for
    /// [`Self::timed`].
    fn advance_step(&self) -> &'static str {
        match &self.state {
            State::Waiting { .. } => "scan",
            State::Scanning(_) => "scan end and join",
            State::Authenticating(_) => "associate",
            State::Joining(_) => "configure",
            State::Handshake { .. } => "handshake",
            State::Connected { .. } | State::Open => "connected",
            State::Leaving { .. } => "leave",
        }
    }

    /// Stop keeping the connection and hand the radio back, as it stands.
    /// The keeper's own state goes with it: the PMK, the handshake and its
    /// keys, the failure count, and a failure [`Link::receive`] has not
    /// reported yet. A scan or departure the radio runs is not retired, and
    /// nothing is sent, so the caller leaves the network and stops the radio
    /// itself.
    pub fn into_radio(self) -> R {
        self.link
    }

    /// The radio, for device models.
    #[cfg(test)]
    pub(crate) fn radio(&self) -> &R {
        &self.link
    }

    /// The radio, for its vendor's setup and for device models.
    pub(crate) fn radio_mut(&mut self) -> &mut R {
        &mut self.link
    }

    /// What the join came to, for [`Link::take_join`] when it changed.
    fn note_join(&mut self, join: crate::Join) {
        if self
            .trial
            .as_ref()
            .is_some_and(|trial| trial.ssid == join.ssid())
        {
            self.end_trial(matches!(join, crate::Join::Joined { .. }));
        }
        if self.joined.as_ref() != Some(&join) {
            self.joined = Some(join.clone());
            self.join = Some(join);
        }
    }

    /// A guest's join came to its first outcome: one that `joined` keeps its
    /// network preferred; one that failed gives the network it replaced its
    /// place and key back, so the keeper goes back to what the boot set.
    fn end_trial(&mut self, joined: bool) {
        let Some(trial) = self.trial.take() else {
            return;
        };
        if joined {
            return;
        }
        self.candidates
            .retain(|(network, _)| network.ssid != trial.ssid);
        if let Some((at, replaced)) = trial.replaced {
            let at = at.min(self.candidates.len());
            self.candidates.insert(at, replaced);
        }
    }

    /// Join `ssid` with `secret` for a guest ([`Link::join_network`]).
    pub fn join_network(&mut self, ssid: &[u8], secret: Secret) -> bool {
        if ssid.is_empty() || ssid.len() > crate::wifi::network::SSID_BYTES {
            return false;
        }
        let now = self.clock.now_us();
        let pmk = secret.pmk(ssid);
        let open = matches!(secret, Secret::Open);
        // A join still on trial gives its place back first.
        self.end_trial(false);
        let same_key = matches!(self.state, State::Connected { .. } | State::Open)
            && self.network.ssid == ssid
            && *self.pmk == *pmk
            && matches!(self.network.secret, Secret::Open) == open;
        let replaced = self
            .candidates
            .iter()
            .position(|(network, _)| network.ssid == ssid)
            .map(|at| (at, self.candidates.remove(at)));
        let network = Network {
            ssid: ssid.to_vec(),
            secret,
            country: self.network.country,
            alternates: Vec::new(),
        };
        self.candidates.insert(0, (network, pmk));
        // The outcome is given even when it repeats the last one, and so are
        // the notices: a refused join says why each time.
        self.joined = None;
        self.noticed.clear();
        if same_key {
            self.note_join(crate::Join::Joined {
                ssid: ssid.to_vec(),
            });
            return true;
        }
        self.trial = Some(Trial {
            ssid: ssid.to_vec(),
            replaced,
            retried: false,
        });
        self.failures = 0;
        self.returns = u8::from(R::RETURNS_AT_ONCE);
        self.ended_on = None;
        // Asked again for the network that just failed, take its other band.
        if self.network.ssid != ssid {
            self.avoided = None;
        }
        // The next scan names the network, which may hide its name.
        self.directed = true;
        self.hold_until = None;
        match self.state {
            // The scan running chooses among the candidates as they are now.
            State::Scanning(_) => {}
            State::Waiting { .. } => self.state = State::Waiting { at: now },
            _ => {
                if self.link.stage() != Stage::Idle {
                    let _ = self.link.deauthenticate(LEAVING);
                }
                self.state = State::Leaving { at: now };
            }
        }
        true
    }

    /// Join nothing while `hold` ([`Link::hold_joins`]); once let go, the
    /// next scan, at once, joins again.
    pub fn hold_joins(&mut self, hold: bool) {
        if core::mem::replace(&mut self.held, hold) == hold {
            return;
        }
        let now = self.clock.now_us();
        match self.state {
            State::Scanning(_) => {}
            State::Waiting { .. } => self.state = State::Waiting { at: now },
            State::Leaving { .. } => {}
            _ if hold => {
                if self.link.stage() != Stage::Idle {
                    let _ = self.link.deauthenticate(LEAVING);
                }
                self.state = State::Leaving { at: now };
            }
            _ => {}
        }
    }

    /// A scan for a guest ([`Link::request_scan`]): one running, or a wait
    /// cut short at most once per [`GUEST_SCAN_INTERVAL_US`]. A wait a
    /// failure set still holds the join after the scan ([`Self::choose`]).
    pub fn request_scan(&mut self) -> bool {
        let now = self.clock.now_us();
        match self.state {
            State::Scanning(_) => true,
            State::Waiting { at } if at <= now => true,
            State::Waiting { at } => {
                if self
                    .scan_requested
                    .is_some_and(|last| now < last.saturating_add(GUEST_SCAN_INTERVAL_US))
                {
                    return false;
                }
                self.scan_requested = Some(now);
                if !self.candidates.is_empty() {
                    self.hold_until = Some(at);
                }
                self.state = State::Waiting { at: now };
                true
            }
            _ => false,
        }
    }

    /// Keep what the scan heard for a guest's list, the strongest record of
    /// each BSS, and refresh the chosen BSS's signal from it.
    fn snapshot(&mut self) {
        let mut heard: Vec<crate::Scanned> = Vec::new();
        for (_, bss) in self.link.bss() {
            let Some(entry) = crate::Scanned::of(bss) else {
                continue;
            };
            match heard.iter_mut().find(|known| known.bssid == entry.bssid) {
                Some(known) if entry.signal_dbm > known.signal_dbm => *known = entry,
                Some(_) => {}
                None => heard.push(entry),
            }
        }
        if let Some(chosen) = &mut self.chosen
            && let Some(again) = heard.iter().find(|entry| entry.bssid == chosen.bssid)
        {
            chosen.signal_dbm = again.signal_dbm;
        }
        self.scanned = heard;
        self.scans += 1;
    }

    /// The joined BSS as it is now: on the channel a switch moved it to, with
    /// the signal and elements a radio that follows its beacons has of it.
    fn refresh(&mut self, now: u64) {
        if now < self.refreshed.saturating_add(REFRESH_US)
            || !matches!(self.state, State::Connected { .. } | State::Open)
        {
            return;
        }
        self.refreshed = now;
        let Some(channel) = self.link.station().current_channel() else {
            return;
        };
        let Some(chosen) = &mut self.chosen else {
            return;
        };
        let record = self
            .link
            .bss()
            .into_iter()
            .find(|(_, bss)| bss.bssid == chosen.bssid && bss.channel == channel)
            .and_then(|(_, bss)| crate::Scanned::of(bss));
        if let Some(record) = record {
            chosen.signal_dbm = record.signal_dbm;
            chosen.elements = record.elements;
        }
        if (chosen.band, chosen.channel) != (channel.band, channel.number) {
            chosen.band = channel.band;
            chosen.channel = channel.number;
            for known in &mut self.scanned {
                if known.bssid == chosen.bssid {
                    known.clone_from(chosen);
                }
            }
        }
    }

    /// A diagnostic, queued for [`Link::take_diagnostic`] once per message, as
    /// wpa_supplicant logs an event: it never fails the link.
    fn fail(&mut self, message: String) {
        if R::FAILS_THROUGH_RECEIVE {
            if self.reported.as_ref() != Some(&message) {
                self.failure = Some(message);
            }
            return;
        }
        if self.noticed.contains(&message) {
            return;
        }
        if self.noticed.len() == MAX_NOTICES {
            self.noticed.remove(0);
        }
        self.noticed.push(message.clone());
        if self.notices.len() == MAX_NOTICES {
            self.notices.pop_front();
        }
        self.notices.push_back(message);
    }

    /// The failure `receive` has not reported yet, for a radio that
    /// [`Radio::FAILS_THROUGH_RECEIVE`].
    fn take_failure(&mut self) -> Option<String> {
        let failure = self.failure.take()?;
        self.reported = Some(failure.clone());
        Some(failure)
    }

    /// Why the radio stopped for good, once it has.
    pub fn lost(&self) -> Option<&str> {
        self.lost.as_deref()
    }

    /// The radio gave up on its hardware. A radio that can recover is reset
    /// step by step and joins again, as `mt7925_mac_reset_work` resets the
    /// chip and mac80211 reconnects. Only a failed attempt waits before the
    /// next; after [`RECOVERY_ATTEMPTS`] failures in a row the radio is lost
    /// for good, and so is one that cannot recover.
    fn recover(&mut self, now: u64) {
        if !self.link.recoverable() {
            self.lose();
            return;
        }
        if now < self.recover_at {
            return;
        }
        if let Some(reason) = self.last_error.take() {
            if self.first_cause.is_none() {
                self.first_cause = Some(reason.clone());
            }
            self.fail(reason);
        }
        let result = self.link.recover();
        if matches!(result, Ok(Recovery::Pending)) {
            let since = *self.recovery_since.get_or_insert(now);
            if R::NAME.starts_with("MT")
                && !R::FAILS_THROUGH_RECEIVE
                && !self.recovery_slow_noted
                && now.saturating_sub(since) >= 5_000_000
            {
                self.recovery_slow_noted = true;
                self.fail(format!(
                    "{}: chip reset {} still running after 5 s",
                    R::NAME,
                    self.recovery_failures + 1
                ));
            }
        } else {
            self.recovery_since = None;
            self.recovery_slow_noted = false;
        }
        match result {
            Ok(Recovery::Pending) => {}
            Ok(Recovery::Done) => {
                self.recovery_failures = 0;
                self.first_cause = None;
                self.fail(format!(
                    "{}: recovered by a chip reset; joining again",
                    R::NAME
                ));
                self.state = State::Waiting { at: now };
            }
            Err(error) => {
                self.recovery_failures += 1;
                let message = format!(
                    "{}: chip reset {} of {RECOVERY_ATTEMPTS} failed: {error}",
                    R::NAME,
                    self.recovery_failures
                );
                if self.recovery_failures >= RECOVERY_ATTEMPTS {
                    let message = match &self.first_cause {
                        Some(cause) => format!("{message} (first failure: {cause})"),
                        None => message,
                    };
                    self.last_error = Some(message);
                    self.lose();
                } else {
                    self.fail(message);
                    self.recover_at = now + RECOVERY_RETRY_US;
                }
            }
        }
    }

    /// Whether the radio is lost and waits for its recovery.
    fn recovering(&self) -> bool {
        self.lost.is_none() && self.link.recoverable() && self.link.stage() == Stage::Lost
    }

    /// The radio gave up on its hardware for good: report why once and stop
    /// retrying against it, as wpa_supplicant stops on an interface that
    /// is removed.
    fn lose(&mut self) {
        let reason = self
            .last_error
            .take()
            .unwrap_or_else(|| format!("{}: the radio stopped for good", R::NAME));
        self.fail(reason.clone());
        self.lost = Some(reason);
    }

    /// `pmksa_cache_add`: keep the SAE exchange's PMKSA with `bssid`,
    /// replacing an older one, the oldest going once the cache is full.
    fn remember(
        &mut self,
        bssid: Mac,
        pmk: Zeroizing<[u8; 32]>,
        pmkid: [u8; 16],
        h2e: bool,
        now: u64,
    ) {
        self.pmksa.retain(|entry| entry.bssid != bssid);
        if self.pmksa.len() == PMKSA_ENTRIES {
            self.pmksa.remove(0);
        }
        self.pmksa.push(Pmksa {
            bssid,
            pmk,
            pmkid,
            h2e,
            expires: now.saturating_add(PMK_LIFETIME_US),
        });
    }

    /// `pmksa_cache_get`: the unexpired PMKSA with `bssid`.
    fn cached(&mut self, bssid: Mac, now: u64) -> Option<(Zeroizing<[u8; 32]>, [u8; 16], bool)> {
        self.pmksa.retain(|entry| entry.expires > now);
        self.pmksa
            .iter()
            .find(|entry| entry.bssid == bssid)
            .map(|entry| (entry.pmk.clone(), entry.pmkid, entry.h2e))
    }

    /// A connection attempt failed: leave it and wait as wpa_supplicant
    /// waits after `failures` attempts. One that resumed a cached PMKSA
    /// drops it, as `wpa_sm_aborted_cached` does, so the next runs SAE.
    fn failed(&mut self, now: u64, message: String) {
        if !matches!(self.state, State::Connected { .. } | State::Open) {
            self.avoided = self.tried.take();
        }
        let resumed = self.resuming.take();
        if let Some(bssid) = resumed {
            self.pmksa.retain(|entry| entry.bssid != bssid);
        }
        let sae = resumed.is_none()
            && match &self.state {
                State::Authenticating(_) => true,
                State::Joining(candidate) => candidate
                    .security
                    .is_some_and(|security| security.akm == Akm::Sae),
                State::Handshake { supplicant, .. } => supplicant.follows_sae(),
                _ => false,
            };
        self.sae_failed = sae.then(|| self.network.ssid.clone());
        if let Some(trial) = &mut self.trial
            && trial.ssid == self.network.ssid
            && !core::mem::replace(&mut trial.retried, true)
        {
            self.fail(message);
            if self.link.stage() != Stage::Idle {
                let _ = self.link.deauthenticate(LEAVING);
            }
            self.state = State::Leaving { at: now };
            return;
        }
        // A guest's join that failed short of its key tells the guest so.
        if self.returns == 0
            && self
                .trial
                .as_ref()
                .is_some_and(|trial| trial.ssid == self.network.ssid)
        {
            self.note_join(crate::Join::Failed {
                ssid: self.network.ssid.clone(),
            });
        }
        let delay = if self.returns > 0 {
            self.returns -= 1;
            RETURN_US
        } else {
            self.failures = self.failures.saturating_add(1);
            failure_delay_us(self.failures)
        };
        self.fail(message);
        if self.link.stage() != Stage::Idle {
            let _ = self.link.deauthenticate(LEAVING);
        }
        self.state = State::Leaving { at: now + delay };
    }

    /// Service the link, take its notices and advance the connection, and
    /// name each stage the connection reaches once, so a log shows where a
    /// join that never connects stops.
    fn poll(&mut self) {
        self.poll_inner();
        let stage = match &self.state {
            State::Waiting { .. } => "waiting to scan",
            State::Scanning(_) => "scanning",
            State::Authenticating(_) => "authenticating (SAE)",
            State::Joining(_) => "joining",
            State::Handshake { .. } => "4-way handshake",
            State::Connected { .. } => "connected",
            State::Open => "connected (open network)",
            State::Leaving { .. } => "leaving the network",
        };
        // MediaTek only, for its bring-up: a radio that fails through
        // receive takes a notice as a failure.
        if stage != self.named_stage {
            self.named_stage = stage;
            self.stage_since = self.clock.now_us();
            if !R::FAILS_THROUGH_RECEIVE && R::NAME.starts_with("MT") {
                self.fail(format!("{}: Wi-Fi stage: {stage}", R::NAME));
            }
        }
    }

    fn poll_inner(&mut self) {
        if self.lost.is_some() {
            return;
        }
        let now = self.clock.now_us();
        // A rotation waits for the frames queued before it to be taken.
        if let State::Connected {
            integrity: integrity @ Some(_),
            ..
        } = &mut self.state
        {
            let key = integrity.take().unwrap();
            if let Err(message) = self.rotate(key) {
                self.failed(now, message);
            }
        }
        if let Err(error) = self.timed("radio service", |keeper| keeper.link.service()) {
            let message = format!("{error}");
            self.fail(message.clone());
            self.last_error = Some(message);
        }
        if self.link.stage() == Stage::Lost {
            self.recover(now);
            return;
        }
        while let Some(event) = self.link.take_event() {
            match event {
                Event::Eapol(ethernet) => self.timed("eapol and keys", |keeper| {
                    keeper.eapol(&ethernet, now);
                }),
                Event::Sae(received) => self.timed("sae", |keeper| keeper.sae(&received, now)),
                Event::SaeEnded(failure) if matches!(self.state, State::Authenticating(_)) => {
                    // The AP refused the exchange: for a guest's join, the
                    // password it gave (wpa_supplicant's WRONG_KEY for SAE).
                    // One that went unanswered says nothing of the password.
                    let refused = !matches!(failure.as_str(), "Timeout" | "Transmit");
                    if refused {
                        self.returns = 0;
                    }
                    if refused
                        && self
                            .trial
                            .as_ref()
                            .is_some_and(|trial| trial.ssid == self.network.ssid)
                    {
                        self.note_join(crate::Join::WrongPassword {
                            ssid: self.network.ssid.clone(),
                        });
                    }
                    // A WPA3-only network's joins all end here, so a radio
                    // that resets itself after unheard ones counts them here.
                    let ended = self.link.join_ended();
                    let mut message = format!("{}: SAE authentication ended: {failure}", R::NAME);
                    if !ended.is_empty() {
                        message.push_str(&format!(" ({ended})"));
                    }
                    self.failed(now, message);
                }
                Event::SaeEnded(_) => {}
                Event::Unsupported(operation) => {
                    self.fail(format!("{} unsupported: {operation}", R::NAME));
                }
                Event::Notice(line) => self.fail(line),
                Event::ConnectionLost => {
                    self.fail(format!("{}: the AP ended the association", R::NAME));
                    if R::RETURNS_AT_ONCE
                        && matches!(self.state, State::Connected { .. } | State::Open)
                    {
                        self.returns = RETURNS;
                        self.seeks = SEEKS;
                        self.ended_on = self.chosen.as_ref().and_then(|chosen| {
                            let bss = self.link.bss();
                            bss.iter()
                                .find(|(_, bss)| bss.bssid == chosen.bssid)
                                .map(|(_, bss)| bss.channel)
                        });
                    }
                    self.state = State::Leaving {
                        at: now + RECONNECT_US,
                    };
                }
                Event::MichaelFailure { pairwise } => self.michael_failure(pairwise, now),
                // `service` reported why.
                Event::FirmwareLost => {
                    self.state = State::Leaving {
                        at: now + RECONNECT_US,
                    };
                }
            }
        }
        if let Err(message) = self.timed("port", Self::complete) {
            self.failed(now, message);
        }
        let step = self.advance_step();
        self.timed(step, |keeper| keeper.advance(now));
        self.refresh(now);
    }

    fn advance(&mut self, now: u64) {
        let stage = self.link.stage();
        if stage == Stage::Lost {
            self.recover(now);
            return;
        }
        match &self.state {
            State::Waiting { at } if now >= *at && stage == Stage::Idle => self.scan(now),
            State::Scanning(_) if stage == Stage::Scanned => self.scanned(now),
            State::Authenticating(authenticating) if authenticating.deriving.is_some() => {
                self.derive(now)
            }
            State::Authenticating(authenticating)
                if authenticating
                    .exchange
                    .as_ref()
                    .is_some_and(Exchange::accepted)
                    && self.link.station().external_authenticated() =>
            {
                self.associate(now)
            }
            State::Joining(_) if stage == Stage::Admitted => self.configure(now),
            // MediaTek: an AP that never answers the association (or a
            // firmware that never reports it) leaves the join waiting for
            // good; mac80211 gives up after its few tries, and so does this.
            State::Joining(_)
                if R::NAME.starts_with("MT")
                    && now.saturating_sub(self.stage_since) >= JOIN_TIMEOUT_US =>
            {
                // Where the join stood (authentication or association), and
                // the link's own stage, for the next bring-up step.
                let message = format!(
                    "{}: the association timed out (station {:?}, link {:?}, {})",
                    R::NAME,
                    self.link.station().phase(),
                    stage,
                    self.link.transmit_detail(),
                );
                self.failed(now, message);
            }
            State::Authenticating(_)
            | State::Joining(_)
            | State::Handshake { .. }
            | State::Connected { .. }
            | State::Open
                if matches!(stage, Stage::Idle | Stage::NeedsDrain) =>
            {
                // How the station's exchange ended (the AP's status or
                // reason, or retries run out unheard), and in the handshake
                // the EAPOL frames so far: an instant failure and a lost
                // handshake look alike without them.
                let ended = self.link.join_ended();
                let mut message = format!("{}: authentication or association failed", R::NAME);
                if !ended.is_empty() {
                    message.push_str(&format!(" ({ended})"));
                }
                if matches!(self.state, State::Handshake { .. }) {
                    let seen = core::mem::take(&mut self.eapol_seen);
                    message.push_str(&format!(
                        " in the 4-way handshake (EAPOL heard={} answered={} early={} refused={:?})",
                        seen.heard, seen.answered, seen.early, seen.refused,
                    ));
                }
                self.failed(now, message);
            }
            State::Handshake { deadline, .. }
                if R::RETURNS_AT_ONCE
                    && self.eapol_seen.heard == 0
                    && now + HANDSHAKE_TIMEOUT_US >= *deadline + FIRST_KEY_US =>
            {
                self.failed(now, format!("{}: the AP sent no key", R::NAME));
            }
            State::Handshake {
                deadline,
                mic_failed,
                supplicant,
                ..
            } if now >= *deadline
                || (R::RETURNS_AT_ONCE
                    && self.eapol_seen.heard != 0
                    && now >= self.eapol_seen.last + NEXT_KEY_US) =>
            {
                self.returns = 0;
                // SAE has proved the passphrase already.
                let proved = supplicant.follows_sae();
                let message = if *mic_failed {
                    "the 4-way handshake failed: the passphrase may be wrong"
                } else {
                    "the 4-way handshake timed out"
                };
                // wpa_supplicant's WRONG_KEY: the AP gave up on, or never
                // finished, the handshake of the key it was given.
                if !proved {
                    self.note_join(crate::Join::WrongPassword {
                        ssid: self.network.ssid.clone(),
                    });
                }
                let seen = core::mem::take(&mut self.eapol_seen);
                let message = format!(
                    "{}: {message} (EAPOL heard={} answered={} early={} refused={:?})",
                    R::NAME,
                    seen.heard,
                    seen.answered,
                    seen.early,
                    seen.refused,
                );
                self.failed(now, message);
            }
            State::Leaving { at } => match stage {
                Stage::NeedsDrain => {
                    // SAFETY: as for the scan above, the departure's removal
                    // event was its last user, and the retirement refuses
                    // while any peer work is queued.
                    if let Err(error) = unsafe { self.link.retire_peer() } {
                        self.fail(format!("{error}"));
                    }
                }
                Stage::Idle => self.state = State::Waiting { at: *at },
                // MediaTek: a departure from a join the AP never answered can
                // wait for good; name it once, with where the station stood.
                _ if R::NAME.starts_with("MT")
                    && !R::FAILS_THROUGH_RECEIVE
                    && self.leaving_named != Some(self.stage_since)
                    && now.saturating_sub(self.stage_since) >= JOIN_TIMEOUT_US =>
                {
                    self.leaving_named = Some(self.stage_since);
                    let message = format!(
                        "{}: still leaving after 10 s (station {:?}, link {:?}, {})",
                        R::NAME,
                        self.link.station().phase(),
                        stage,
                        self.link.transmit_detail(),
                    );
                    self.fail(message);
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// `wpa_supplicant_req_scan`: a scan with the wildcard SSID on every
    /// channel that may transmit, 2.4 and 5 GHz first and 6 GHz after them as
    /// cfg80211 splits a scan. It probes where the channel permits and listens
    /// elsewhere, as mac80211 scans NO_IR channels passively within one active
    /// scan, so each runs in those two parts. `scan_ssid` has wpa_supplicant
    /// name a hidden network; with nobody to set that here, a scan names the
    /// network once the last one missed it, so that a visible network's name
    /// stays off the air.
    fn scan(&mut self, now: u64) {
        self.listens = 0;
        self.narrow = None;
        if self.seeks == 0 {
            self.ended_on = None;
        }
        if let Some(channel) = self.ended_on {
            self.seeks -= 1;
            let ssids = if self.link.probes(channel) {
                vec![Vec::new()]
            } else {
                Vec::new()
            };
            if let Ok(part) = scan::Request::new(vec![channel], ssids, Vec::new()) {
                self.narrow = Some(now);
                return self.next_scan(now, vec![part]);
            }
        }
        let mut ssids = vec![Vec::new()];
        if self.directed {
            // The wildcard and as many saved names as a scan carries,
            // preferred first.
            ssids.extend(
                self.candidates
                    .iter()
                    .map(|(network, _)| network.ssid.clone())
                    .take(crate::wifi::scan::MAX_SSIDS - 1),
            );
        }
        let parts = [&[Band::Ghz2, Band::Ghz5][..], &[Band::Ghz6]]
            .into_iter()
            .flat_map(|bands| {
                let (active, passive): (Vec<_>, Vec<_>) = bands
                    .iter()
                    .flat_map(|&band| self.link.channels(band))
                    .map(|(channel, _)| channel)
                    .partition(|&channel| self.link.probes(channel));
                [(active, ssids.clone()), (passive, Vec::new())]
            })
            .filter(|(channels, _)| !channels.is_empty())
            .map(|(channels, ssids)| scan::Request::new(channels, ssids, Vec::new()))
            .collect::<Result<Vec<_>, _>>();
        // With no channel on any band the scan ends before the radio hears
        // anything: say so, where each such scan was silent "not found".
        if parts.as_ref().is_ok_and(Vec::is_empty) {
            self.fail(format!(
                "{}: no channel to scan (2.4, 5 and 6 GHz all empty)",
                R::NAME
            ));
        }
        match parts {
            Ok(parts) => self.next_scan(now, parts),
            Err(error) => {
                self.fail(format!("{} scan: {error:?}", R::NAME));
                self.state = State::Waiting {
                    at: now + SCAN_INTERVAL_US,
                };
            }
        }
    }

    /// A scan part completed: retire it, then run the next.
    fn scanned(&mut self, now: u64) {
        // SAFETY: the link is polled with the device's interrupts masked, so
        // the scan's completion event was its last user; the retirement
        // itself refuses while receive work is queued.
        if let Err(error) = unsafe { self.link.retire_scan() } {
            return self.fail(format!("{error}"));
        }
        if let State::Scanning(parts) = &mut self.state {
            let parts = core::mem::take(parts);
            self.next_scan(now, parts);
        }
    }

    /// Start the first of `parts`, or choose a BSS once none remains. A
    /// 6 GHz part scans what `cfg80211_scan_6ghz` plans from the BSSes the
    /// parts before it found, with wpa_supplicant's colocated 6 GHz scan.
    fn next_scan(&mut self, now: u64, mut parts: Vec<scan::Request>) {
        let part = loop {
            if parts.is_empty() {
                return self.choose(now);
            }
            let part = parts.remove(0);
            if part.channels()[0].band != Band::Ghz6 {
                break part;
            }
            let options = scan::six_ghz::Options {
                colocated: true,
                bssid: None,
            };
            match self.link.six_ghz_scan(&part, options) {
                Ok(Some(planned)) => break planned,
                Ok(None) => {}
                Err(error) => self.fail(format!("{error}")),
            }
        };
        self.state = match self.link.begin_scan(part, SCAN_BUDGET_US) {
            Ok(_) => State::Scanning(parts),
            Err(error) => {
                self.fail(format!("{error}"));
                State::Waiting {
                    at: now + SCAN_INTERVAL_US,
                }
            }
        };
    }

    /// Join the strongest BSS whose security the station supports of the
    /// preferred network, or, when no BSS of it is usable, of the saved
    /// alternate with the strongest such BSS ([`outranks`]); after an SAE
    /// exchange when that is the security. A 6 GHz BSS whose power type its
    /// channel bars is not one cfg80211 connects to. A failure names the
    /// preferred network only: an alternate is "saved network N".
    ///
    /// The association takes its BSS's beacon (`AssociationContext`), which
    /// an active scan's 10 to 30 ms on a channel seldom hears: a BSS known by
    /// its probe response alone is listened for on its channel first, up to
    /// [`BEACON_LISTENS`] times: a listen can miss the beacon, and the BSS
    /// that ranks first after it can be another one.
    fn choose(&mut self, now: u64) {
        self.snapshot();
        // A guest's scan that cut a failure's wait short joins nothing.
        if let Some(at) = self.hold_until.take()
            && at > now
        {
            self.state = State::Waiting { at };
            return;
        }
        if self.candidates.is_empty() || self.held {
            self.state = State::Waiting {
                at: now + IDLE_SCAN_US,
            };
            return;
        }
        // The candidate index, the BSS and its security, none for an open
        // network.
        let mut best: Option<(usize, R::Handle, &Bss, Option<Security>)> = None;
        // The candidate index and why its BSS was refused, the preferred
        // network's reason first.
        let mut refusal: Option<(usize, String)> = None;
        let avoided = self.avoided;
        let signal = |bss: &Bss| match bss.signal_dbm {
            _ if !R::RETURNS_AT_ONCE => bss.signal_dbm.unwrap_or(i8::MIN),
            _ if avoided == Some(bss.bssid) => i8::MIN,
            Some(signal) => signal.saturating_add(advantage(bss.channel.band, signal)),
            None => i8::MIN + 1,
        };
        let six = self.link.channels(Band::Ghz6);
        let observed = self.link.bss();
        for &(handle, bss) in &observed {
            if self
                .narrow
                .is_some_and(|began| !self.link.heard_since(handle, began))
            {
                continue;
            }
            let Some(index) = self
                .candidates
                .iter()
                .position(|(network, _)| bss.ssid.as_deref() == Some(&network.ssid[..]))
            else {
                continue;
            };
            let refuse = |refusal: &mut Option<(usize, String)>, reason: String| {
                if refusal.as_ref().is_none_or(|(at, _)| index < *at) {
                    *refusal = Some((index, reason));
                }
            };
            if bss.channel.band == Band::Ghz6 && !power_type_usable(bss, &six) {
                refuse(
                    &mut refusal,
                    format!(
                        "is on 6 GHz channel {} only as an AP whose power type the channel bars",
                        bss.channel.number
                    ),
                );
                continue;
            }
            let secret = &self.candidates[index].0.secret;
            let passphrase = matches!(secret, Secret::Passphrase(_));
            let outranks_best = |best: &Option<(usize, R::Handle, &Bss, Option<Security>)>| {
                best.as_ref()
                    .is_none_or(|&(at, _, b, _)| outranks((index, signal(bss)), (at, signal(b))))
            };
            if matches!(secret, Secret::Open) {
                // key_mgmt=NONE: a BSS without privacy, RSN or WPA alone.
                if protected(bss) {
                    refuse(
                        &mut refusal,
                        String::from("is protected, and the network has no key"),
                    );
                } else if outranks_best(&best) {
                    best = Some((index, handle, bss, None));
                }
                continue;
            }
            // An AP whose SAE failed may still take the passphrase by PSK,
            // where it offers both.
            let security = (passphrase
                && self.sae_failed.as_deref() == Some(&self.candidates[index].0.ssid[..]))
            .then(|| Security::select_on(bss.channel.band, &bss.elements, false).ok())
            .flatten()
            .map_or_else(
                || Security::select_on(bss.channel.band, &bss.elements, passphrase),
                Ok,
            );
            match security {
                Ok(security) => {
                    if outranks_best(&best) {
                        best = Some((index, handle, bss, Some(security)));
                    }
                }
                Err(reason) => {
                    refuse(
                        &mut refusal,
                        format!("offers no supported security: {reason:?}"),
                    );
                }
            }
        }
        self.directed = best.is_none() && refusal.is_none();
        // A guest's network (always the preferred one while on trial) that
        // the scan missed or refused, while another may be joined.
        let trial = self
            .trial
            .as_ref()
            .filter(|_| best.as_ref().is_none_or(|&(index, ..)| index != 0))
            .map(|trial| match refusal {
                Some((0, _)) => crate::Join::Failed {
                    ssid: trial.ssid.clone(),
                },
                _ => crate::Join::NotInRange {
                    ssid: trial.ssid.clone(),
                },
            });
        if let (Some(crate::Join::NotInRange { .. }), Some(missed)) = (&trial, &mut self.trial)
            && !core::mem::replace(&mut missed.retried, true)
        {
            self.directed = true;
            self.state = State::Waiting { at: now };
            return;
        }
        if let Some((_, _, bss, _)) = &best
            && bss.kind == scan::result::Kind::ProbeResponse
            && bss.channel.band != Band::Ghz6
            && self.listens < BEACON_LISTENS
            && let Ok(listen) = scan::Request::new(vec![bss.channel], Vec::new(), Vec::new())
        {
            self.listens += 1;
            return self.next_scan(now, vec![listen]);
        }
        if best.is_none() && self.narrow.is_some() {
            self.state = State::Waiting { at: now + SEEK_US };
            return;
        }
        let Some((index, handle, bss, security)) = best else {
            let preferred = String::from_utf8_lossy(&self.candidates[0].0.ssid).into_owned();
            let others = self.candidates.len() - 1;
            if refusal.is_none() {
                self.note_join(crate::Join::NotInRange {
                    ssid: self.candidates[0].0.ssid.clone(),
                });
            } else if let Some(trial) = trial {
                self.note_join(trial);
            }
            self.fail(match (refusal, others) {
                (Some((0, reason)), _) => format!("{}: {preferred} {reason}", R::NAME),
                (Some((at, reason)), _) => format!(
                    "{}: {preferred} not found, and saved network {at} {reason}",
                    R::NAME
                ),
                (None, 0) => format!("{}: {preferred} not found", R::NAME),
                (None, others) => format!(
                    "{}: {preferred} not found, nor any of the {others} other saved networks",
                    R::NAME
                ),
            });
            self.state = State::Waiting {
                at: now + SCAN_INTERVAL_US,
            };
            return;
        };
        let bss = bss.clone();
        drop(observed);
        self.tried = Some(bss.bssid);
        self.chosen = crate::Scanned::of(&bss);
        // The rest of the attempt (SAE, association, the handshake) is the
        // chosen network's.
        self.network = self.candidates[index].0.clone();
        self.pmk = self.candidates[index].1.clone();
        // Ended after the choice: the trial's end reorders the candidates.
        if let Some(trial) = trial {
            self.note_join(trial);
        }
        let Some(security) = security else {
            let started =
                self.association_for(&bss, None, None, None)
                    .and_then(|(join, profile)| {
                        self.link
                            .join(handle, join, profile)
                            .map_err(|error| format!("{error}"))
                    });
            match started {
                Ok(()) => self.state = State::Joining(Box::new(open_candidate(&bss))),
                Err(message) => self.failed(now, message),
            }
            return;
        };
        let cached = (R::RESUMES_PMKSA && security.akm == Akm::Sae)
            .then(|| self.cached(bss.bssid, now))
            .flatten();
        let started = if let Some((pmk, pmkid, h2e)) = cached {
            // pmksa_cache_get: resume the AP's PMKSA by open-system
            // authentication and its PMKID, as wpa_supplicant's SME does.
            let rsnxe = h2e.then_some(&sae::H2E_RSNXE[..]);
            self.resuming = Some(bss.bssid);
            self.association_with(&bss, security, rsnxe, Some(pmkid))
                .and_then(|(join, profile)| {
                    self.link
                        .join(handle, join, profile)
                        .map_err(|error| format!("{error}"))?;
                    Ok(State::Joining(Box::new(cached_candidate(
                        &bss,
                        security,
                        pmk,
                        rsnxe,
                        Some(pmkid),
                    ))))
                })
        } else if security.akm == Akm::Sae {
            self.authenticate(handle, bss, security)
                .map(State::Authenticating)
        } else {
            self.association(&bss, security, None)
                .and_then(|(join, profile)| {
                    self.link
                        .join(handle, join, profile)
                        .map_err(|error| format!("{error}"))?;
                    Ok(State::Joining(Box::new(candidate(
                        &bss,
                        security,
                        self.pmk.clone(),
                        None,
                    ))))
                })
        };
        match started {
            Ok(state) => self.state = state,
            Err(message) => self.failed(now, message),
        }
    }

    /// `sme_send_authentication` for SAE: claim the BSS's peer and send the
    /// exchange's commit, its element by hash-to-element when the AP's RSNXE
    /// offers it.
    fn authenticate(
        &mut self,
        handle: R::Handle,
        bss: Bss,
        security: Security,
    ) -> Result<Box<Authenticating<R::Handle>>, String> {
        let Secret::Passphrase(passphrase) = &self.network.secret else {
            return Err(format!("{}: SAE needs the network's passphrase", R::NAME));
        };
        let (join, profile) = self.association(&bss, security, None)?;
        let links = self.links(&bss, &join.request)?;
        let session = if bss.channel.band == Band::Ghz6 {
            // The exchange binds the RSN element and RSNXE the association
            // will carry.
            let mut elements = security.element();
            elements.extend_from_slice(&sae::H2E_RSNXE);
            let selection = Selection::new(elements)
                .map_err(|error| format!("{} 6 GHz SAE selection: {error:?}", R::NAME))?;
            self.link.begin_six_ghz_external_authentication(
                handle,
                selection,
                profile,
                links.as_ref().map(|links| links.affiliation),
                SAE_BUDGET_US,
            )
        } else {
            self.link.begin_external_authentication(
                handle,
                profile,
                links.as_ref().map(|links| links.affiliation),
                SAE_BUDGET_US,
            )
        }
        .map_err(|error| format!("{error}"))?;
        let derivation = Derivation::for_rsnxe(connection::find(&bss.elements, 244));
        let deriving =
            sae::Deriving::for_session(&session, derivation, passphrase.as_bytes(), None)
                .map_err(|error| format!("{} SAE: {error:?}", R::NAME))?;
        Ok(Box::new(Authenticating {
            handle,
            bss,
            security,
            session,
            deriving: Some(deriving),
            exchange: None,
            h2e: derivation == Derivation::HashToElement,
            links,
        }))
    }

    /// One bounded share of the password element's derivation; the step
    /// that finds it sends the exchange's first commit.
    fn derive(&mut self, now: u64) {
        let State::Authenticating(authenticating) = &mut self.state else {
            return;
        };
        let Some(deriving) = authenticating.deriving.as_mut() else {
            return;
        };
        let entropy = &self.entropy;
        let mut unavailable = None;
        let mut random = || {
            let mut bytes = [0; 32];
            if let Err(error) = entropy.fill(&mut bytes) {
                unavailable = Some(error);
            }
            bytes
        };
        let stepped = deriving.step(&mut random);
        if let Some(error) = unavailable {
            return self.failed(now, format!("{} SAE: {error}", R::NAME));
        }
        let exchange = match stepped {
            Ok(Some(exchange)) => exchange,
            Ok(None) => return,
            Err(error) => return self.failed(now, format!("{} SAE: {error:?}", R::NAME)),
        };
        let commit = exchange.commit();
        authenticating.deriving = None;
        authenticating.exchange = Some(exchange);
        let session = authenticating.session.clone();
        if let Err(message) = self.send_sae(&session, commit) {
            self.failed(now, message);
        }
    }

    /// `ieee80211_mgd_assoc` for an AP MLD: when the NIC reports MLO and
    /// `bss` is a link of an AP MLD that `request` associates with as EHT
    /// with PMF, on 6 GHz only for a radio with `six_ghz_links`: the station
    /// takes a random address on it and requests one more link as
    /// `mt76_select_links` picks it.
    fn links(
        &self,
        bss: &Bss,
        request: &AssociationRequest,
    ) -> Result<Option<Links<R::Handle>>, String> {
        let Some((ap, link_id)) = ap_mld(bss) else {
            return Ok(None);
        };
        let multi_link = self
            .link
            .advertisement(bss.channel.band)
            .map_err(|error| format!("{error}"))?
            .multi_link;
        let six_ghz = self.link.six_ghz_links();
        if (bss.channel.band == Band::Ghz6 && !six_ghz)
            || multi_link != Some(true)
            || request.pmf().is_none()
            || request.modern().map(|modern| modern.mode()) != Some(Mode::Eht)
        {
            return Ok(None);
        }
        // The links run on channels that may transmit, and on 6 GHz under a
        // power type the channel allows.
        let usable = |other: &Bss| {
            let channels = self.link.channels(other.channel.band);
            match other.channel.band {
                Band::Ghz6 => six_ghz && power_type_usable(other, &channels),
                _ => channels
                    .iter()
                    .any(|&(channel, _)| channel == other.channel),
            }
        };
        let observed = self.link.bss();
        let other = other_link(bss, ap, &observed, usable)
            .map(|(link_id, handle, other)| (link_id, handle, other.clone()));
        let affiliation = Affiliation {
            mld: Mld {
                local: self.link.mac(),
                ap,
            },
            link_id,
            local: self.random_address()?,
        };
        let other = match other {
            Some((link_id, handle, bss)) => Some(OtherLink {
                link_id,
                local: self.random_address()?,
                handle,
                bss,
            }),
            None => None,
        };
        Ok(Some(Links { affiliation, other }))
    }

    /// `eth_random_addr`: a random locally administered unicast address.
    fn random_address(&self) -> Result<Mac, String> {
        let mut address = [0; 6];
        self.entropy
            .fill(&mut address)
            .map_err(|error| format!("{} link address: {error}", R::NAME))?;
        address[0] = (address[0] & 0xfe) | 0x02;
        Ok(Mac(address))
    }

    /// The multi-link setup of `links` with the AP MLD whose setup link is
    /// `bss`, each other link requested as it would associate alone, and the
    /// links the handshakes key. The station MLD reports mt7925's MLD
    /// capabilities, one simultaneous link, and the radio's EML capabilities.
    fn multi_link(
        &self,
        links: &Links<R::Handle>,
        bss: &Bss,
        security: Security,
        rsnxe: Option<&[u8]>,
    ) -> Result<(Setup, MultiLink), String> {
        let affiliation = links.affiliation;
        let mut requested = Vec::new();
        let mut keyed = vec![keyed_link(affiliation.link_id, affiliation.local, bss)];
        if let Some(other) = &links.other {
            let (join, _) = self.association(&other.bss, security, rsnxe)?;
            let observation = self
                .link
                .observation(other.handle)
                .map_err(|error| format!("{error}"))?;
            requested.push(mlo::Link {
                link_id: other.link_id,
                local: other.local,
                observation,
                request: join.request,
            });
            keyed.push(keyed_link(other.link_id, other.local, &other.bss));
        }
        Ok((
            Setup {
                association: affiliation,
                mld_capabilities: 0,
                eml_capabilities: self.link.eml_capabilities(),
                links: requested,
            },
            MultiLink {
                association: affiliation.link_id,
                links: keyed,
            },
        ))
    }

    /// Send one SAE frame of `session`.
    fn send_sae(&mut self, session: &external::Session, frame: sae::Frame) -> Result<(), String> {
        self.link
            .transmit_external_authentication(
                session,
                external::Frame {
                    transaction: frame.transaction,
                    status: frame.status,
                    data: &frame.data,
                },
            )
            .map(|_| ())
            .map_err(|error| format!("{error}"))
    }

    /// One SAE frame from the AP: the exchange's answer goes back to it.
    fn sae(&mut self, received: &Received, now: u64) {
        let State::Authenticating(authenticating) = &mut self.state else {
            return;
        };
        if !Arc::ptr_eq(received.session(), &authenticating.session) {
            return;
        }
        // Nothing the AP sends precedes the station's first commit.
        let Some(exchange) = authenticating.exchange.as_mut() else {
            return;
        };
        let reply = match exchange.receive_from(received) {
            Ok(reply) => reply,
            Err(sae::Error::Confirm) => {
                return self.failed(
                    now,
                    format!(
                        "{}: SAE confirm failed: the passphrase may be wrong",
                        R::NAME
                    ),
                );
            }
            Err(error) => return self.failed(now, format!("{} SAE: {error:?}", R::NAME)),
        };
        let session = authenticating.session.clone();
        if let Some(frame) = reply
            && let Err(message) = self.send_sae(&session, frame)
        {
            self.failed(now, message);
        }
    }

    /// `sme_associate` once SAE authenticated the station: its PMK keys the
    /// handshake, and the request carries no PMKID (`sae_pmkid_in_assoc`).
    fn associate(&mut self, now: u64) {
        let State::Authenticating(authenticating) =
            core::mem::replace(&mut self.state, State::Scanning(Vec::new()))
        else {
            return;
        };
        let Authenticating {
            handle,
            bss,
            security,
            session,
            exchange,
            h2e,
            links,
            ..
        } = *authenticating;
        let Some(pmk) = exchange.as_ref().and_then(Exchange::pmk) else {
            return self.failed(now, format!("{}: SAE gave no PMK", R::NAME));
        };
        // pmksa_cache_add after SAE, for a single-link AP.
        if links.is_none()
            && let Some(pmkid) = exchange.as_ref().and_then(Exchange::pmkid)
        {
            self.remember(bss.bssid, pmk.clone(), pmkid, h2e, now);
        }
        let rsnxe = h2e.then_some(&sae::H2E_RSNXE[..]);
        let started =
            self.association(&bss, security, rsnxe)
                .and_then(|(mut join, _)| {
                    let mut candidate = candidate(&bss, security, pmk, rsnxe);
                    if let Some(links) = &links {
                        let (setup, keyed) = self.multi_link(links, &bss, security, rsnxe)?;
                        join.request = join.request.with_multi_link(setup).map_err(|error| {
                            format!("{} multi-link request: {error:?}", R::NAME)
                        })?;
                        candidate.bssid = links.affiliation.mld.ap;
                        candidate.links = Some(keyed);
                    }
                    self.link
                        .associate_external(&session, handle, join)
                        .map_err(|error| format!("{error}"))?;
                    Ok(candidate)
                });
        match started {
            Ok(candidate) => self.state = State::Joining(Box::new(candidate)),
            Err(message) => self.failed(now, message),
        }
    }

    /// `ieee80211_mgd_assoc`: the association request and station profile
    /// for `bss` on mac80211's mode and channel, its RSN element with an SAE
    /// exchange's `rsnxe`.
    fn association(
        &self,
        bss: &Bss,
        security: Security,
        rsnxe: Option<&[u8]>,
    ) -> Result<(Join, R::Profile), String> {
        self.association_with(bss, security, rsnxe, None)
    }

    /// The association whose RSN element names `pmkid`.
    fn association_with(
        &self,
        bss: &Bss,
        security: Security,
        rsnxe: Option<&[u8]>,
        pmkid: Option<[u8; 16]>,
    ) -> Result<(Join, R::Profile), String> {
        self.association_for(bss, Some(security), rsnxe, pmkid)
    }

    /// The association under `security`, or an open network's without
    /// privacy or RSN element and with an open port.
    fn association_for(
        &self,
        bss: &Bss,
        security: Option<Security>,
        rsnxe: Option<&[u8]>,
        pmkid: Option<[u8; 16]>,
    ) -> Result<(Join, R::Profile), String> {
        let band = bss.channel.band;
        let advertisement = self
            .link
            .advertisement(band)
            .map_err(|error| format!("{error}"))?;
        let peer = Capabilities::parse(band, Role::AccessPoint, &bss.elements)
            .map_err(|error| format!("{} AP capabilities: {error:?}", R::NAME))?;
        let operations = Operations::parse(&bss.elements)
            .map_err(|error| format!("{} AP operation: {error:?}", R::NAME))?;
        let channels = self.link.channels(band);
        let chosen = mode::determine(
            &advertisement.capabilities,
            &peer,
            &operations,
            bss.channel,
            Channels(&channels),
        )
        .map_err(|refusal| format!("{}: {refusal:?}", R::NAME))?;
        let spectrum = connection::spectrum_management(bss.capabilities).then(|| {
            let power = self.link.regulated_power_dbm(bss.channel.frequency_mhz);
            (
                power.clamp(0, 127) as i8,
                self.link.supported_channels(band),
            )
        });
        let own_rsn = security
            .map(|security| security.element_with(pmkid))
            .unwrap_or_default();
        let elements = connection::request_elements(
            &Request {
                ssid: &self.network.ssid,
                rsn: &own_rsn,
                rsnxe,
                mode: chosen.mode,
                wmm: peer.wmm().is_some(),
                spectrum,
            },
            &advertisement.elements,
        );
        let mut local = Capabilities::parse(band, Role::Station, &elements)
            .map_err(|error| format!("{} request capabilities: {error:?}", R::NAME))?;
        if local.he().is_some() {
            local = local
                .with_local_he_source_maps(advertisement.he_source_maps)
                .map_err(|error| format!("{} request capabilities: {error:?}", R::NAME))?;
        }
        let rates = local.rates().supported & peer.rates().supported;
        let mut capability = connection::capability(band, chosen.mode, spectrum.is_some());
        if security.is_none() {
            capability &= !connection::PRIVACY;
        }
        let width = chosen.definition.width;
        let request = if security.is_some_and(|security| security.management.is_some()) {
            AssociationRequest::new_modern_with_local_pmf(
                capability,
                R::LISTEN_INTERVAL,
                elements,
                local,
                chosen.mode,
                width,
            )
        } else {
            AssociationRequest::new_modern_with_local(
                capability,
                R::LISTEN_INTERVAL,
                elements,
                local,
                chosen.mode,
                width,
            )
        }
        .map_err(|error| format!("{} association request: {error:?}", R::NAME))?;
        let dtim_period = connection::find(&bss.elements, 5)
            .and_then(|tim| tim.get(1).copied())
            .filter(|&period| period != 0)
            .unwrap_or(1);
        // mac80211 uses the short slot time on 5 GHz and wherever the AP does.
        let slot_time = if band != Band::Ghz2 || bss.capabilities & (1 << 10) != 0 {
            9
        } else {
            20
        };
        let profile = self
            .link
            .profile(Peer {
                bssid: bss.bssid,
                channel: bss.channel,
                basic_rates: peer.rates().basic,
                supported_rates: rates,
                beacon_interval: bss.beacon_interval,
                dtim_period,
                slot_time,
            })
            .map_err(|error| format!("{error}"))?;
        let join = Join {
            bssid: bss.bssid,
            channel: bss.channel,
            policy: if security.is_some() {
                PortPolicy::Controlled
            } else {
                PortPolicy::Open
            },
            request,
        };
        Ok((join, profile))
    }

    /// Configure the association the AP accepted, then await message 1. A
    /// radio whose configuration waits for its own time ([`Radio::deferred`])
    /// with the admission still held ([`Stage::Admitted`]) stays joining and
    /// is asked again at the next poll; any other failure fails the join.
    fn configure(&mut self, now: u64) {
        let State::Joining(candidate) =
            core::mem::replace(&mut self.state, State::Scanning(Vec::new()))
        else {
            return;
        };
        match self.link.configure() {
            Ok(()) => {}
            Err(error) if R::deferred(&error) && self.link.stage() == Stage::Admitted => {
                self.state = State::Joining(candidate);
                return;
            }
            Err(error) => return self.failed(now, format!("{error}")),
        }
        let mut links = candidate.links;
        if let Some(links) = &mut links {
            // The links the AP MLD accepted, the setup link among them.
            let accepted: Vec<u8> = self
                .link
                .station()
                .link_contexts()
                .iter()
                .filter_map(|context| context.affiliation())
                .map(|affiliation| affiliation.link_id)
                .chain([links.association])
                .collect();
            for link in &mut links.links {
                link.accepted = accepted.contains(&link.link_id);
            }
        }
        let Some(security) = candidate.security else {
            // key_mgmt=NONE: the association opens the port.
            self.note_join(crate::Join::Joined {
                ssid: self.network.ssid.clone(),
            });
            self.state = State::Open;
            self.failures = 0;
            return;
        };
        match Supplicant::new(
            security.suites(),
            candidate.pmk,
            self.link.mac(),
            candidate.bssid,
            candidate.own_rsn,
            candidate.peer_rsn,
        )
        .and_then(|supplicant| match links {
            Some(links) => supplicant.with_multi_link(links),
            None => Ok(supplicant),
        }) {
            Ok(supplicant) => {
                self.eapol_seen = EapolSeen {
                    early: self.eapol_seen.early,
                    ..EapolSeen::default()
                };
                self.state = State::Handshake {
                    supplicant: Box::new(supplicant),
                    bssid: candidate.bssid,
                    deadline: now + HANDSHAKE_TIMEOUT_US,
                    mic_failed: false,
                    ptk: None,
                    integrity: None,
                    link_integrity: Vec::new(),
                    management: None,
                }
            }
            Err(error) => self.failed(now, format!("{} supplicant: {error:?}", R::NAME)),
        }
    }

    /// One EAPOL frame from the AP: answer it, install the keys it carries
    /// and, once message 3 has, open the port.
    fn eapol(&mut self, ethernet: &[u8], now: u64) {
        if ethernet.get(12..14) != Some(&EAPOL.to_be_bytes()[..]) {
            return;
        }
        let mut nonce = [0; 32];
        if let Err(error) = self.entropy.fill(&mut nonce) {
            return self.failed(now, format!("{} SNonce: {error}", R::NAME));
        }
        let (supplicant, bssid, ptk) = match &mut self.state {
            State::Handshake {
                supplicant, bssid, ..
            } => (supplicant, *bssid, None),
            State::Connected {
                supplicant,
                bssid,
                ptk,
                ..
            } => (supplicant, *bssid, Some(*ptk)),
            _ => {
                self.eapol_seen.early = self.eapol_seen.early.saturating_add(1);
                return;
            }
        };
        self.eapol_seen.heard = self.eapol_seen.heard.saturating_add(1);
        self.eapol_seen.last = now;
        let step = match supplicant.receive(&ethernet[14..], &mut || nonce) {
            Ok(step) => step,
            // wpa_supplicant drops a frame that does not verify.
            Err(error) => {
                self.eapol_seen.refused = Some(error);
                if let (crate::wifi::supplicant::Error::Mic, State::Handshake { mic_failed, .. }) =
                    (error, &mut self.state)
                {
                    *mic_failed = true;
                }
                return;
            }
        };
        let answers = u32::from(step.reply.is_some());
        self.eapol_seen.answered = self.eapol_seen.answered.saturating_add(answers);
        if let Err(message) = self.apply(step, bssid, ptk) {
            self.failed(now, message);
        }
    }

    /// `wpa_supplicant_event_michael_mic_failure`: the AP hears of each
    /// failure, and a second within a minute leaves it for a minute.
    fn michael_failure(&mut self, pairwise: bool, now: u64) {
        let State::Connected {
            supplicant,
            bssid,
            ptk,
            ..
        } = &mut self.state
        else {
            return;
        };
        let (bssid, ptk) = (*bssid, *ptk);
        let step = Step {
            reply: supplicant.michael_report(pairwise),
            ..Step::default()
        };
        if let Err(message) = self.apply(step, bssid, Some(ptk)) {
            return self.failed(now, message);
        }
        let last = self.michael_failed.replace(now);
        if last.is_some_and(|last| now < last + COUNTERMEASURES_US) {
            self.fail(format!("{}: TKIP countermeasures started", R::NAME));
            let _ = self.link.deauthenticate(MICHAEL_FAILURE);
            self.state = State::Leaving {
                at: now + COUNTERMEASURES_US,
            };
        }
    }

    /// Send a handshake step's reply, then install its keys as
    /// wpa_supplicant does after message 4.
    fn apply(&mut self, step: Step, bssid: Mac, ptk: Option<KeyIdentity>) -> Result<(), String> {
        if let Some(reply) = step.reply {
            let mut frame = Vec::with_capacity(14 + reply.len());
            frame.extend_from_slice(&bssid.0);
            frame.extend_from_slice(&self.link.mac().0);
            frame.extend_from_slice(&EAPOL.to_be_bytes());
            frame.extend_from_slice(&reply);
            self.link
                .send_control(&frame, ptk)
                .map_err(|error| format!("{error}"))?;
        }
        let pairwise = step
            .pairwise
            .map(|key| {
                self.link
                    .install_key(true, key.index, &key.material, key.receive)
            })
            .transpose()
            .map_err(|error| format!("{error}"))?;
        if let Some(key) = step.group {
            self.link
                .install_key(false, key.index, &key.material, key.receive)
                .map_err(|error| format!("{error}"))?;
        }
        // Each other link's GTK goes to its AP's broadcast WCID.
        for link in step.links {
            let key = link.group;
            self.link
                .install_link_key(link.link_id, key.index, &key.material, key.receive)
                .map_err(|error| format!("{error}"))?;
            if let Some(key) = link.integrity {
                let pending = match &mut self.state {
                    State::Handshake { link_integrity, .. }
                    | State::Connected { link_integrity, .. } => link_integrity,
                    _ => return Err(format!("{}: link keys outside the handshake", R::NAME)),
                };
                // A retransmitted authenticated KDE replaces only a pending,
                // unsubmitted update for the same link and management index.
                if let Some(position) = pending
                    .iter()
                    .position(|(id, old)| *id == link.link_id && old.index == key.index)
                {
                    pending.remove(position);
                }
                pending.push((link.link_id, key));
            }
        }
        match &mut self.state {
            State::Handshake { ptk, integrity, .. } => {
                *ptk = pairwise.or(*ptk);
                *integrity = step.integrity.or(integrity.take());
            }
            State::Connected { ptk, .. } => {
                *ptk = pairwise.unwrap_or(*ptk);
                if let Some(key) = step.integrity {
                    self.rotate(key)?;
                }
            }
            _ => {}
        }
        self.complete()
    }

    /// Keep secondary IGTKs pending across native TX/notices and key commands,
    /// just as the setup link's IGTK waits for message 4 to drain.
    fn complete_link_management_keys(&mut self) -> Result<bool, String> {
        loop {
            let pending = match &mut self.state {
                State::Handshake { link_integrity, .. }
                | State::Connected { link_integrity, .. } => link_integrity,
                _ => return Ok(true),
            };
            let Some((link_id, key)) = pending.first() else {
                return Ok(true);
            };
            // SAFETY: the authenticated handshake supplied this link's KDE.
            // The sole polled radio owner serializes key publication with all
            // prior hardware/RX/IRQ/work and deferred users; a busy native
            // queue preserves the key here until the driver reports retirement.
            match unsafe {
                self.link.install_link_management_key(
                    *link_id,
                    key.index,
                    &key.material,
                    key.receive,
                )
            } {
                Ok(kept) => {
                    pending.remove(0);
                    if !kept {
                        self.fail(format!("{} unsupported: MLO link IGTKs; another link's group-addressed robust management frames reach the OS unverified", R::NAME));
                    }
                }
                Err(error) if R::deferred(&error) => return Ok(false),
                Err(error) => return Err(format!("{error}")),
            }
        }
    }

    /// Install message 3's IGTK once the link drained the frames before it,
    /// message 4 among them, then open the port.
    fn complete(&mut self) -> Result<(), String> {
        if !self.complete_link_management_keys()? {
            return Ok(());
        }
        let State::Handshake {
            ptk: Some(ptk),
            integrity,
            management,
            ..
        } = &mut self.state
        else {
            return Ok(());
        };
        let (ptk, pending, protected) = (*ptk, integrity.take(), management.is_some());
        let epoch = self
            .link
            .station()
            .association_epoch()
            .ok_or_else(|| format!("{}: the association ended", R::NAME))?;
        let installed = match pending {
            // SAFETY: this association's authenticated handshake gave the
            // IGTK, and the link is polled with the device's interrupts
            // masked, so no earlier key user remains.
            Some(key) => match unsafe {
                self.link
                    .install_management_key(epoch, key.index, &key.material, key.receive)
            } {
                Ok(session) => {
                    // The port may yet wait for the key's firmware answer.
                    if let State::Handshake { management, .. } = &mut self.state {
                        *management = Some(session);
                    }
                    true
                }
                Err(error) if R::deferred(&error) => {
                    if let State::Handshake { integrity, .. } = &mut self.state {
                        *integrity = Some(key);
                    }
                    return Ok(());
                }
                Err(error) => return Err(format!("{error}")),
            },
            None => false,
        };
        if !installed && !protected && self.link.station().requires_protected_management() {
            return Ok(());
        }
        match self.link.authorize_port(epoch) {
            Ok(()) => {}
            Err(error) if R::deferred(&error) => return Ok(()),
            Err(error) => return Err(format!("{error}")),
        }
        let State::Handshake {
            supplicant,
            bssid,
            management,
            ..
        } = core::mem::replace(&mut self.state, State::Scanning(Vec::new()))
        else {
            unreachable!("matched above")
        };
        // The resumed PMKSA keyed the handshake: it stays cached.
        self.resuming = None;
        self.note_join(crate::Join::Joined {
            ssid: self.network.ssid.clone(),
        });
        self.state = State::Connected {
            supplicant,
            bssid,
            ptk,
            management,
            integrity: None,
            link_integrity: Vec::new(),
        };
        self.failures = 0;
        Ok(())
    }

    /// Rotate the protected-management transport to a rekeyed IGTK, once the
    /// link holds no frame received before it.
    fn rotate(&mut self, key: IntegrityKey) -> Result<(), String> {
        let State::Connected {
            management,
            integrity,
            ..
        } = &mut self.state
        else {
            return Ok(());
        };
        let session = management
            .as_ref()
            .ok_or_else(|| format!("{}: an IGTK without management protection", R::NAME))?;
        // SAFETY: as for the initial IGTK.
        match unsafe {
            self.link
                .rotate_management_key(session, key.index, &key.material, key.receive)
        } {
            Ok(session) => *management = Some(session),
            Err(error) if R::deferred(&error) => *integrity = Some(key),
            Err(error) => return Err(format!("{error}")),
        }
        Ok(())
    }
}

impl<R: Radio> Link for Keeper<R> {
    fn mac(&self) -> Mac {
        self.link.mac()
    }
    fn carrier(&mut self) -> bool {
        self.poll();
        self.lost.is_none() && self.link.carrier()
    }
    /// The radio's own wait where it names one (the RTL8852CE's
    /// `WIFI_CARRIER_WAIT_US`); otherwise [`CARRIER_WAIT_US`], a scan, a
    /// join and the handshake, where a wired PHY's wait would end first.
    fn carrier_wait_us(&self) -> u64 {
        match self.link.carrier_wait_us() {
            crate::WIRED_CARRIER_WAIT_US => CARRIER_WAIT_US,
            own => own,
        }
    }
    /// Each distinct message once.
    fn take_diagnostic(&mut self) -> Option<String> {
        self.notices.pop_front()
    }
    /// A recovering radio is polled for its steps.
    fn signals(&self) -> bool {
        self.lost.is_none() && !self.recovering() && self.link.signals()
    }
    fn due_us(&self) -> Option<u64> {
        self.lost.is_none().then(|| self.link.due_us()).flatten()
    }
    fn transmit(&mut self, frame: &[u8]) -> Result<(), LinkError> {
        if let Some(lost) = &self.lost {
            return Err(LinkError::Adapter(lost.clone()));
        }
        if self.recovering() {
            return Err(LinkError::NoCarrier);
        }
        match self.link.transmit(frame) {
            // The next poll recovers the radio.
            Err(_) if self.recovering() => Err(LinkError::NoCarrier),
            result => result,
        }
    }
    /// A notice is never an error here: only a radio lost for good, or the
    /// radio's own receive error, is.
    fn receive(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        self.poll();
        if let Some(lost) = &self.lost {
            return Err(LinkError::Adapter(lost.clone()));
        }
        if let Some(failure) = self.take_failure() {
            return Err(LinkError::Adapter(failure));
        }
        if self.recovering() {
            return Ok(None);
        }
        match self.link.receive() {
            // The next poll recovers the radio.
            Err(_) if self.recovering() => Ok(None),
            result => result,
        }
    }
    fn diagnostic(&mut self) -> Option<String> {
        self.link.diagnostic()
    }
    fn slowest_step(&mut self) -> Option<(&'static str, u64)> {
        self.slowest.take()
    }
    fn take_join(&mut self) -> Option<crate::Join> {
        self.join.take()
    }
    fn scan_generation(&self) -> u64 {
        self.scans
    }
    fn scan_results(&self) -> Vec<crate::Scanned> {
        self.scanned.clone()
    }
    fn request_scan(&mut self) -> bool {
        Keeper::request_scan(self)
    }
    fn hold_joins(&mut self, hold: bool) {
        Keeper::hold_joins(self, hold);
    }
    fn join_network(&mut self, ssid: &[u8], secret: Secret) -> bool {
        Keeper::join_network(self, ssid, secret)
    }
    fn association(&self) -> Option<crate::Scanned> {
        matches!(self.state, State::Connected { .. } | State::Open)
            .then(|| self.chosen.clone())
            .flatten()
    }
}

#[cfg(test)]
pub(crate) mod tests;
