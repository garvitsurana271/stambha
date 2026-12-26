//! The mount's own network client over the host's first network adapter:
//! the restore client's signing-server requests (TSS), the
//! connectivity check (`--network-check`) and a remote install image's
//! ranged downloads (`engine::remote`), which share it.
//!
//! UEFI's Simple Network Protocol ends with boot services, and the request
//! is made during the restore, long after ExitBootServices, so the client
//! runs the runtime's dual-stack client (`stela_runtime::net`) over the adapter's
//! after-EBS driver (`stela_drivers::net::virtio`, `stela_drivers::net::igc`
//! for an Intel I225/I226, `stela_drivers::net::e1000e` for an Intel 82574L,
//! `stela_drivers::net::igb` for supported Intel 82575–I211 copper adapters,
//! or `stela_drivers::usb::cdc` for a USB Ethernet
//! adapter). Its registers and DMA pages are identity-mapped in the
//! loader's root, so every frame moves inside that root
//! (`storage::RestoreRoot`), as block and input I/O do.

mod security;
use super::storage::{DOMAIN_NET, RestoreRoot};
use crate::Refusal;
use crate::Result;
use crate::output;
use alloc::{format, rc::Rc, string::String, sync::Arc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    mem::ManuallyDrop,
};
use stela_boot_core::host_locks::Domain;
use stela_boot_core::network_link::{self, LinkStep, LinkWait, Search};
use stela_contracts::refuse;
use stela_drivers::{
    Clock,
    net::{Link, LinkError, Mac},
    probe::{Absent, Adapter},
};
use stela_runtime::net::{
    Backoff, HttpPost, HttpRequest, HttpTransfer, NetError, Stack, TlsUnavailable, Transfer,
    stack::DOWNLOAD_BUFFER,
};
use stela_soc::machine::AppleDevices;

/// One restore-time opaque TCP relay window. TLS stays end to end between the
/// original Apple guest process and its requested server.
pub const RELAY_BUFFER: usize = 1 << 20;

/// No adapter a native driver runs: what to connect, as the screen says it.
/// How long an install without a network waits for one
/// ([`HostNetwork::wait_for_one`]) before it stops.
const WAIT_MS: u64 = 15 * 60 * 1000;
/// How often that wait looks for a link, and how often it tries an adapter
/// whose link gave no address again.
const WAIT_LOOK_MS: u64 = 500;
const WAIT_RETRY_MS: u64 = 60_000;
/// What to do about it, as the screen says it meanwhile.
const WAIT_ADVICE: &str = "Installing macOS needs the internet. Plug in an Ethernet cable, or plug in your phone and turn on USB tethering now. Keep the phone unlocked. The install goes on by itself.";

const NO_ADAPTER: &str = "No supported network adapter. Connect wired Ethernet: most Intel and Realtek adapters, Aquantia adapters, Broadcom's BCM5720, BCM5761 and BCM5762, a Realtek or ASIX USB adapter, an Android phone with USB tethering on, or an iPhone that already trusts this computer for USB tethering.";
/// What the screen says when DHCP gives the first adapter no lease.
const NO_LEASE: &str = "No automatic network address. Connect Ethernet to a network with DHCPv4 or IPv6 router advertisements, or set an address with `stambha settings --ipv4 ADDRESS/PREFIX` on another computer. Stateful DHCPv6 is unsupported.";

/// The host's network adapters and the loader root they are reached in.
/// Adapters left in it are dropped in that root.
pub struct Links {
    pub devices: Vec<Adapter>,
    pub root: u64,
}

impl Drop for Links {
    fn drop(&mut self) {
        let devices = core::mem::take(&mut self.devices);
        if !devices.is_empty() {
            in_loader_root(self.root, || drop(devices));
        }
    }
}

impl Links {
    /// Each adapter's carrier now, in order, read in the loader's root.
    fn carriers(&mut self) -> Vec<bool> {
        let mut carriers = Vec::new();
        let devices = &mut self.devices;
        in_loader_root(self.root, || {
            carriers = devices.iter_mut().map(|device| device.carrier()).collect();
        });
        carriers
    }

    /// Poll the Wi-Fi adapters, whose keepers scan and join only then.
    fn poll_wireless(&mut self) {
        if !self.devices.iter().any(|device| device.wireless()) {
            return;
        }
        let devices = &mut self.devices;
        in_loader_root(self.root, || {
            for device in devices.iter_mut().filter(|device| device.wireless()) {
                device.carrier();
            }
        });
    }

    /// Let the USB adapters that left the bus go ([`Adapter::gone`]).
    fn drop_gone(&mut self) {
        let devices = &mut self.devices;
        in_loader_root(self.root, || devices.retain(|device| !device.gone()));
    }

    /// The adapters with carrier now first, each group in probe order: a
    /// cable in the second of two adapters is tried first, not after the
    /// first adapter's whole wait for a link. An iPhone that has not opened
    /// its tethering link (only charging, say) comes last, so no other
    /// adapter waits behind its link wait.
    fn carrier_first(&mut self) {
        let carriers = self.carriers();
        let mut paired: Vec<(bool, Adapter)> = carriers
            .into_iter()
            .zip(core::mem::take(&mut self.devices))
            .collect();
        paired.sort_by_key(|(carrier, device)| (!carrier, device.idle_phone()));
        self.devices = paired.into_iter().map(|(_, device)| device).collect();
    }
}

/// Run `release` in the loader's root, the only root that maps the host
/// devices' registers and DMA pages: dropping a device can drive it (`Igc`
/// stops its controller, a USB Bluetooth controller closes its endpoints),
/// and outside that root its first register access faults. A processor already inside the host drivers
/// (`storage::open`'s probe) is in that root and holds their lock.
pub(super) fn in_loader_root(root: u64, release: impl FnOnce()) {
    let _root = (!super::storage::host_drivers_held_here()).then(|| {
        // SAFETY: the loader root `storage::open` captured, which maps the
        // adapters; the processor's pinned record is active, as for every
        // `RootLink` call.
        unsafe { RestoreRoot::enter(root) }
    });
    release();
}

struct RootLink {
    /// Dropped only in the loader's root ([`in_loader_root`]).
    device: ManuallyDrop<Adapter>,
    root: u64,
    domain: Domain,
    frames: Rc<Frames>,
    /// The configured Wi-Fi network's name for a Wi-Fi adapter, empty for a
    /// wired one: hidden in what the link says ([`Self::hidden`]).
    ssid: Vec<u8>,
    /// The names of the networks set for this boot ([`NETWORKS`]) and of
    /// those macOS's own Wi-Fi menu asked the adapter to join
    /// ([`Self::join_network_now`]), hidden as `ssid` is.
    guest_names: Vec<Vec<u8>>,
}

/// The frames an adapter took and gave, for the log line of an attempt that
/// got no address: an adapter with a link that received nothing is told
/// apart from a network that never answered.
#[derive(Default)]
struct Frames {
    sent: Cell<u64>,
    received: Cell<u64>,
}

impl Frames {
    fn count(cell: &Cell<u64>) {
        cell.set(cell.get().saturating_add(1));
    }
}

impl RootLink {
    /// `ssid` is the configured Wi-Fi network's name (`--wifi`), kept for a
    /// Wi-Fi adapter alone.
    fn new(device: Adapter, root: u64, ssid: Option<&str>) -> Self {
        let (ssid, guest_names) = match device.wireless() {
            true => (
                ssid.unwrap_or_default().as_bytes().to_vec(),
                NETWORKS
                    .0
                    .try_borrow()
                    .map(|networks| networks.iter().map(|(name, _)| name.clone()).collect())
                    .unwrap_or_default(),
            ),
            false => (Vec::new(), Vec::new()),
        };
        let domain = if device.is_usb() {
            Domain::Shared
        } else {
            DOMAIN_NET
        };
        Self {
            device: ManuallyDrop::new(device),
            root,
            domain,
            frames: Rc::default(),
            ssid,
            guest_names,
        }
    }

    /// The adapter, for another owner that drops it in the loader's root
    /// ([`Links`]).
    fn into_device(self) -> Adapter {
        let mut link = ManuallyDrop::new(self);
        // SAFETY: `link` is never dropped or used again: its frame counts
        // and network name are dropped here and its device is moved out
        // once.
        unsafe {
            drop(core::ptr::read(&link.frames));
            drop(core::ptr::read(&link.ssid));
            drop(core::ptr::read(&link.guest_names));
            ManuallyDrop::take(&mut link.device)
        }
    }

    /// `error` with the Wi-Fi network's name hidden
    /// (`network_link::hide_ssid`): a Wi-Fi adapter's connection keeper
    /// names the network in its failures, which reach the boot as the
    /// link's errors, and from there its log, its screen and the guest
    /// network's lines. A wired adapter's, with no name, stay as they are.
    fn hidden(&self, error: LinkError) -> LinkError {
        match error {
            LinkError::Adapter(why) => LinkError::Adapter(self.hide(&why)),
            error => error,
        }
    }

    /// `text` with every network name the link knows hidden: the
    /// configured one, the saved ones and each macOS asked to join; and any
    /// MAC address masked.
    fn hide(&self, text: &str) -> String {
        let text = self
            .guest_names
            .iter()
            .fold(network_link::hide_ssid(text, &self.ssid), |text, name| {
                network_link::hide_ssid(&text, name)
            });
        stela_contracts::masked::mask_line(&text).into_owned()
    }

    /// The adapter's state line (`Link::diagnostic`) with the network's
    /// name hidden, as in [`Self::hidden`].
    fn state(&self, state: Option<String>) -> Option<String> {
        state.map(|state| self.hide(&state))
    }

    /// Send `frame` inside the host drivers.
    fn send(&mut self, frame: &[u8]) -> Result<(), LinkError> {
        self.device
            .transmit(frame)
            .inspect(|()| Frames::count(&self.frames.sent))
            .map_err(|error| self.hidden(error))
    }

    /// The adapter's next frame, inside the host drivers.
    fn arrived(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        self.device
            .receive()
            .inspect(|frame| {
                if frame.is_some() {
                    Frames::count(&self.frames.received);
                }
            })
            .map_err(|error| self.hidden(error))
    }

    /// [`Link::transmit`] for a service turn, which does not wait for the
    /// controller's lock: `None` while another processor holds it.
    fn transmit_now(&mut self, frame: &[u8]) -> Option<Result<(), LinkError>> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        Some(self.send(frame))
    }

    /// [`Link::carrier`] for a service turn, as [`Self::transmit_now`].
    fn carrier_now(&mut self) -> Option<bool> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        Some(self.device.carrier())
    }

    /// Whether the adapter left the bus ([`Adapter::gone`]), as
    /// [`Self::transmit_now`].
    fn gone_now(&mut self) -> Option<bool> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        Some(self.device.gone())
    }

    /// The adapter's own state line (`Link::diagnostic`) for a service
    /// turn, as [`Self::transmit_now`]: `None` while another processor holds it.
    fn diagnostic_now(&mut self) -> Option<Option<String>> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        let state = self.device.diagnostic();
        Some(self.state(state))
    }

    /// The Wi-Fi link's join outcome (`Link::take_join`) for a service
    /// turn, as [`Self::transmit_now`].
    fn join_now(&mut self) -> Option<Option<stela_drivers::net::Join>> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        Some(self.device.take_join())
    }

    /// The adapter's queued notices (`Link::take_diagnostic`) for a
    /// service turn, as [`Self::transmit_now`], names and addresses hidden
    /// ([`Self::hide`]): a join that missed its network names it.
    fn notices_now(&mut self) -> Option<Vec<String>> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        let mut notices = Vec::new();
        while notices.len() < 8
            && let Some(notice) = self.device.take_diagnostic()
        {
            notices.push(self.hide(&notice));
        }
        Some(notices)
    }

    /// The Wi-Fi network the adapter is on, none for a wired one: memory
    /// only, no register.
    fn network(&self) -> Option<Vec<u8>> {
        self.device.association().map(|network| network.ssid)
    }

    /// [`Link::adopt_station`] for a service turn, as
    /// [`Self::transmit_now`].
    fn adopt_now(&mut self, mac: Mac) -> Option<bool> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        Some(self.device.adopt_station(mac))
    }

    /// [`Link::receive`] for a service turn, as [`Self::transmit_now`].
    fn receive_now(&mut self) -> Option<Result<Option<Vec<u8>>, LinkError>> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        Some(self.arrived())
    }

    /// [`Link::request_scan`] for a service turn, as [`Self::transmit_now`].
    fn request_scan_now(&mut self) -> Option<bool> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        Some(self.device.request_scan())
    }

    /// [`Link::hold_joins`] for a service turn, as [`Self::transmit_now`].
    fn hold_joins_now(&mut self, hold: bool) -> Option<()> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        self.device.hold_joins(hold);
        Some(())
    }

    /// [`Link::join_network`] for a service turn, as [`Self::transmit_now`]:
    /// the network's name is hidden in the link's lines from then on.
    fn join_network_now(
        &mut self,
        ssid: &[u8],
        secret: stela_drivers::net::wifi::network::Secret,
    ) -> Option<bool> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::try_enter_domain(self.root, self.domain) }?;
        if !self.guest_names.iter().any(|name| name == ssid) {
            self.guest_names.push(ssid.to_vec());
        }
        Some(self.device.join_network(ssid, secret))
    }
}

impl Drop for RootLink {
    fn drop(&mut self) {
        // SAFETY: taken once, here; the field is never used again.
        let device = unsafe { ManuallyDrop::take(&mut self.device) };
        in_loader_root(self.root, || drop(device));
    }
}

impl Link for RootLink {
    fn mac(&self) -> Mac {
        self.device.mac()
    }
    fn carrier(&mut self) -> bool {
        // SAFETY: the loader root `storage::open` captured maps this
        // device.
        let _root = unsafe { RestoreRoot::enter_domain(self.root, self.domain) };
        self.device.carrier()
    }
    fn transmit(&mut self, frame: &[u8]) -> Result<(), LinkError> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::enter_domain(self.root, self.domain) };
        self.send(frame)
    }
    fn receive(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::enter_domain(self.root, self.domain) };
        self.arrived()
    }
    fn receive_reusing(&mut self, frame: &mut Vec<u8>) -> Result<bool, LinkError> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::enter_domain(self.root, self.domain) };
        self.device
            .receive_reusing(frame)
            .inspect(|&received| {
                if received {
                    Frames::count(&self.frames.received);
                }
            })
            .map_err(|error| self.hidden(error))
    }
    fn signals(&self) -> bool {
        self.device.signals()
    }
    fn diagnostic(&mut self) -> Option<String> {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::enter_domain(self.root, self.domain) };
        let state = self.device.diagnostic();
        self.state(state)
    }
    fn retarget(&mut self, message: stela_drivers::bus::irq::MsiMessage) -> bool {
        // SAFETY: as in `carrier`.
        let _root = unsafe { RestoreRoot::enter_domain(self.root, self.domain) };
        self.device.retarget(message)
    }
    fn carrier_wait_us(&self) -> u64 {
        self.device.carrier_wait_us()
    }
    fn due_us(&self) -> Option<u64> {
        self.device.due_us()
    }
}

/// The PC's clock, moving the screen's running step as the stack waits. It
/// reads the device clock (`host::device_counter`) on whichever processor
/// serves the host, so the stack's time never goes back when its calls move
/// between processors. A read past `cut` fails, which ends a Wi-Fi
/// adapter's wait for an address (`network_link::Cut`); a wired adapter's
/// is never cut.
struct Ticking {
    clock: Clock,
    cut: Rc<network_link::Cut>,
}

impl stela_runtime::net::Clock for Ticking {
    fn now_us(&self) -> Result<u64, stela_runtime::net::ClockError> {
        crate::status::tick();
        let now = self
            .clock
            .try_now_us()
            .map_err(stela_runtime::net::ClockError::Calibration)?;
        if self.cut.passed(now) {
            return Err(stela_runtime::net::ClockError::Unavailable);
        }
        Ok(now)
    }
    /// The adapter's completion signal wakes the boot processor, which runs
    /// the stack.
    fn sleep(&self, until_us: u64) -> Result<(), stela_runtime::net::ClockError> {
        let now = self
            .clock
            .try_now_us()
            .map_err(stela_runtime::net::ClockError::Calibration)?;
        if until_us > now {
            super::host::sleep_for(until_us - now);
        }
        Ok(())
    }
}

pub struct HostNetwork {
    stack: Stack<RootLink, Ticking>,
    security: Result<Arc<stela_tls::ClientConfig>, TlsUnavailable>,
    /// The address and adapter, for the screen.
    description: String,
    clock: Clock,
    fixed: Fixed,
    /// The adapter is a Wi-Fi chip, whose link comes back by itself.
    wireless: bool,
    /// The network left the adapter it opened on ([`Self::move_on`]).
    moved: bool,
    /// The adapters it left, still started: dropping one can take long, and
    /// the network may go back to it.
    left: Vec<RootLink>,
    /// The search for another adapter, for a request that waits.
    search: Search,
    /// The transfers open on the stack, which end with it.
    transfers: usize,
    /// When the stack was last polled, for [`Self::keep_due`].
    polled: u64,
    /// The link's carrier at its last look, and when that was.
    up: bool,
    looked: u64,
    /// The Wi-Fi network the address is on.
    joined: Option<Vec<u8>>,
    /// The last failure of a poll nothing asked for, logged once.
    failing: Option<NetError>,
}

/// The addresses `--ipv4` and `--dns` set, for each stack the network runs.
struct Fixed {
    ipv4: Option<stela_boot_core::options::StaticIpv4>,
    gateway: Option<core::net::Ipv4Addr>,
    dns: Vec<core::net::IpAddr>,
}

/// How often [`HostNetwork::look`] reads the link's carrier.
const LOOK_MILLIS: u64 = 100;

impl HostNetwork {
    /// Try each native adapter, those with carrier first, until DHCPv4 or
    /// IPv6 SLAAC provides a usable address. A Wi-Fi adapter's wait goes on
    /// past its connection keeper's failures until its carrier wait and the
    /// DHCP wait have passed (`network_link::address`). A failed adapter
    /// keeps its diagnostic while the next is tried, and stays in `links`
    /// with every adapter not tried, for the guest network
    /// ([`GuestNetwork::open`]).
    pub fn open(
        links: &mut Links,
        clock: Clock,
        handoff: &crate::handoff::Handoff,
        options: &stela_boot_core::options::System,
    ) -> Result<Self> {
        let security = security::native(handoff);
        match &security {
            Ok(_) => output::arguments(format_args!(
                "NETWORK TLS certificate time: the firmware RTC carried forward on the invariant TSC\n"
            )),
            Err(unavailable) => {
                output::arguments(format_args!("NETWORK TLS unavailable: {unavailable}\n"))
            }
        }
        let mut failures = Vec::new();
        links.carrier_first();
        // Each adapter is owned by a `RootLink` or still by `links` on every
        // path out, so it is dropped in the loader's root.
        let mut next = 0;
        while next < links.devices.len() {
            let mut link = RootLink::new(
                links.devices.remove(next),
                links.root,
                // The network joined first, whose name failures say.
                options.wifi_prefer.as_deref().or(options.ssid.as_deref()),
            );
            let driver = link.device.driver();
            let wireless = link.device.wireless();
            let location = String::from(link.device.location());
            // The stack takes the station address once, when it is made: a
            // Wi-Fi chip names its own only once its firmware runs.
            if wireless && !station_address(&mut link, "NETWORK") {
                failures.push(format!("{location}: no station address."));
                links.devices.insert(next, link.into_device());
                next += 1;
                continue;
            }
            let frames = Rc::clone(&link.frames);
            output::arguments(format_args!(
                "NETWORK candidate driver={driver} adapter={location} mac={}\n",
                stela_contracts::masked::Mac(&link.mac().0)
            ));
            crate::status::progress(&format!("adapter {location}"));
            let mut seed = [0u8; 8];
            crate::random::fill(&mut seed)
                .map_err(|_| refuse!("secure host entropy is unavailable for the network stack"))?;
            let cut = Rc::new(network_link::Cut::new(wireless, link.carrier_wait_us()));
            let ticking = Ticking {
                clock,
                cut: Rc::clone(&cut),
            };
            let mut stack = Stack::new(link, ticking, u64::from_le_bytes(seed))
                .map_err(|error| refuse!("host network stack: {error}", %error))?;
            if let Some(ipv4) = options.ipv4 {
                stack
                    .set_ipv4(ipv4.address, ipv4.prefix, options.ipv4_gateway)
                    .map_err(|error| refuse!("host network --ipv4 {ipv4}: {error}", %error))?;
            }
            if !options.dns.is_empty() {
                stack
                    .set_dns(&options.dns)
                    .map_err(|error| refuse!("host network --dns: {error}", %error))?;
            }
            let mut waiting = |seconds: u64| {
                crate::status::progress(&format!(
                    "adapter {location}: waiting for the link, {seconds} s"
                ));
            };
            // A Wi-Fi adapter's keeper fails and tries again on its own,
            // and its failure reaches the stack as the link's: the wait is
            // driven past it until its cut. A wired adapter's ends at its
            // first failure.
            let (addressed, retried) =
                network_link::address(&cut, || stack.automatic_waiting(&mut waiting));
            // The DHCP lease, or what the exchange did without one.
            for note in stack.take_notes() {
                output::arguments(format_args!("NETWORK adapter {location} {note}\n"));
            }
            if !retried.is_empty() {
                output::arguments(format_args!("NETWORK adapter {location} {retried}\n"));
            }
            match addressed {
                Ok(config) => {
                    output::arguments(format_args!("NETWORK driver={driver}\n"));
                    output::arguments(format_args!(
                        "NETWORK adapter={location} addresses={:?} dns={:?}\n",
                        config.addresses, config.dns
                    ));
                    // Taken on IPv6 alone: what DHCPv4 did meanwhile, and
                    // which resolvers lookups ask without a network's.
                    for note in stack.admission_notes() {
                        output::arguments(format_args!("NETWORK adapter {location} {note}\n"));
                    }
                    let addresses: Vec<String> = config
                        .addresses
                        .iter()
                        .map(alloc::string::ToString::to_string)
                        .collect();
                    let description = format!("{} on adapter {location}", addresses.join(", "));
                    let joined = stack.link_mut().network();
                    let now = output::now();
                    return Ok(Self {
                        stack,
                        description,
                        security,
                        clock,
                        fixed: Fixed {
                            ipv4: options.ipv4,
                            gateway: options.ipv4_gateway,
                            dns: options.dns.clone(),
                        },
                        wireless,
                        moved: false,
                        left: Vec::new(),
                        search: Search::Idle,
                        transfers: 0,
                        polled: now,
                        up: true,
                        looked: now,
                        joined,
                        failing: None,
                    });
                }
                Err(error) => {
                    output::arguments(format_args!(
                        "NETWORK adapter {location} failed: {error}; frames sent={} received={}\n",
                        frames.sent.get(),
                        frames.received.get()
                    ));
                    if let Some(dhcp) = stack.dhcp_summary() {
                        output::arguments(format_args!(
                            "NETWORK adapter {location} dhcp: {dhcp}\n"
                        ));
                    }
                    // What the adapter's own registers and rings say then,
                    // where its driver keeps them: a dead receive or
                    // transmit path is told apart from a silent network.
                    if let Some(state) = stack.link_mut().diagnostic() {
                        output::arguments(format_args!(
                            "NETWORK adapter {location} state: {state}\n"
                        ));
                    }
                    failures.push(match error {
                        stela_runtime::net::NetError::NoCarrier => {
                            stela_drivers::probe::no_link(&location, wireless)
                        }
                        error => format!("{location}: no address ({error})."),
                    });
                    // It stays started, in its place, for the guest network:
                    // its link may come up later. Unused, it is stopped with
                    // the rest (`Links`).
                    links.devices.insert(next, stack.into_link().into_device());
                    next += 1;
                    output::arguments(format_args!(
                        "NETWORK adapter {location} kept started, free for the guest network\n"
                    ));
                }
            }
        }
        if failures.is_empty() {
            Err(refuse!("{NO_ADAPTER}", NO_ADAPTER))
        } else {
            // One line each: the screen shows every line of the refusal on
            // its own.
            Err(refuse!(
                "{NO_LEASE}\n{failures}",
                NO_LEASE,
                failures = failures.join("\n")
            ))
        }
    }

    /// An install's network after [`Self::open`] gave `refusal`: waits for
    /// a cable, a phone's USB tethering or a USB adapter, and opens it.
    ///
    /// A phone drops its tethering when the PC's USB ports are taken over
    /// from the firmware, as their reset looks to it like an unplugged
    /// cable. 0.6.6 then saw it leave ("SET_CONFIGURATION: USB transaction
    /// error"), looked no more and stopped the install (Marie, an HP laptop
    /// with a Galaxy phone). The USB ports are served here as they are while
    /// macOS runs, and an adapter that starts joins `links`. Keyboards and
    /// pointers that arrive meanwhile go to `inputs`.
    pub fn wait_for_one(
        refusal: crate::Refusal,
        links: &mut Links,
        usb: &mut super::usb::HostUsb,
        inputs: &mut Vec<stela_drivers::input::InputDevice>,
        clock: Clock,
        handoff: &crate::handoff::Handoff,
        options: &stela_boot_core::options::System,
    ) -> Result<Self> {
        let mut refusal = refusal;
        output::arguments(format_args!(
            "NETWORK waiting up to {} s for one: {refusal}\n",
            WAIT_MS / 1000
        ));
        crate::status::info(WAIT_ADVICE);
        let mut carriers = links.carriers();
        let start = output::now();
        let (mut looked, mut tried, mut shown) = (start, start, u64::MAX);
        let mut polled = start;
        loop {
            let waited = output::millis_since(start);
            if waited >= WAIT_MS {
                output::arguments(format_args!("NETWORK wait ended without one\n"));
                return Err(refusal);
            }
            super::step_watchdog::progress();
            crate::status::tick();
            let left = (WAIT_MS - waited) / 1000;
            if left / 5 != shown {
                shown = left / 5;
                crate::status::progress(&format!(
                    "waiting for a cable or your phone's USB tethering, {} min {:02} s left",
                    left / 60,
                    left % 60
                ));
            }
            inputs.extend(usb.poll());
            let arrived = usb.take_links();
            let mut open = !arrived.is_empty();
            for link in arrived {
                output::arguments(format_args!(
                    "NETWORK adapter {} joined during the wait\n",
                    link.location()
                ));
                links.devices.insert(0, link);
            }
            // A Wi-Fi network that comes back joins again only while its
            // chip is polled steadily, not at each look.
            if !open && output::millis_since(polled) >= network_link::keep_every_ms(true, false) {
                polled = output::now();
                links.poll_wireless();
            }
            if !open && output::millis_since(looked) >= WAIT_LOOK_MS {
                looked = output::now();
                links.drop_gone();
                let now = links.carriers();
                // A link that came up; or one that was up and gave no
                // address, after a while.
                open = now.len() == carriers.len()
                    && now
                        .iter()
                        .zip(&carriers)
                        .any(|(&now, &before)| now && !before)
                    || now.contains(&true) && output::millis_since(tried) >= WAIT_RETRY_MS;
                carriers = now;
            }
            if !open {
                core::hint::spin_loop();
                continue;
            }
            match Self::open(links, clock, handoff, options) {
                Ok(network) => return Ok(network),
                Err(error) => {
                    output::arguments(format_args!("NETWORK still none: {error}\n"));
                    refusal = error;
                }
            }
            (tried, shown) = (output::now(), u64::MAX);
            carriers = links.carriers();
        }
    }

    /// The address and adapter, as the screen names them.
    pub fn describe(&self) -> &str {
        &self.description
    }

    /// Whether the host service is to poll the network now ([`Self::keep`]):
    /// not while its transfers do.
    pub fn keep_due(&self) -> bool {
        let steady = self.waits() || !self.stack.addressed();
        output::millis_since(self.polled) >= network_link::keep_every_ms(steady, self.transfers > 0)
    }

    /// Keep the network alive between the requests that use it: its Wi-Fi
    /// link's keeper answers the access point and joins again after a drop,
    /// and DHCP renews its lease, only when polled. The restore asks Apple
    /// for signatures about 15 minutes after the network opened, and again
    /// between a request's attempts.
    ///
    /// The host service calls it, which one processor at a time holds, so it
    /// never runs beside a request. `guest` is macOS's network, whose
    /// adapter a request that waits may move to ([`Self::move_on`]).
    pub fn keep(&mut self, guest: Option<&mut GuestNetwork>) {
        self.look();
        if self.search == Search::Asked {
            self.search = match self.ready() {
                true => Search::Idle,
                false => match self.move_on(guest) {
                    true => Search::Found,
                    false => Search::Nowhere,
                },
            };
        }
        self.polled = output::now();
        // A link without carrier is said by `look`; another failure once.
        if let Err(error) = self.stack.poll()
            && error != NetError::NoCarrier
            && self.failing.as_ref() != Some(&error)
        {
            output::arguments(format_args!(
                "NETWORK adapter {} while unused: {error}\n",
                self.stack.link_mut().device.location()
            ));
            self.failing = Some(error);
        }
        for note in self.stack.take_notes() {
            output::arguments(format_args!(
                "NETWORK adapter {} {note}\n",
                self.stack.link_mut().device.location()
            ));
        }
    }

    /// The link's carrier, read every [`LOOK_MILLIS`] and as it was while
    /// another processor is inside the host drivers. Each change is logged,
    /// a loss with the adapter's own state, and so are the Wi-Fi keeper's
    /// notices. A link that joined another network has its address asked
    /// for anew, unless a transfer still uses the old one.
    fn look(&mut self) -> bool {
        if output::millis_since(self.looked) < LOOK_MILLIS {
            return self.up;
        }
        let link = self.stack.link_mut();
        let Some(up) = link.carrier_now() else {
            return self.up;
        };
        self.looked = output::now();
        for notice in link.notices_now().unwrap_or_default() {
            output::arguments(format_args!("HOST Wi-Fi NOTICE {notice}\n"));
        }
        if up != self.up {
            self.up = up;
            let state = match up {
                true => None,
                false => link.diagnostic_now().flatten(),
            };
            output::arguments(format_args!(
                "NETWORK adapter {} link {}{}\n",
                link.device.location(),
                if up { "up" } else { "down" },
                state.map_or(String::new(), |state| format!(": {state}"))
            ));
        }
        if up
            && self.transfers == 0
            && let Some(network) = link.network()
        {
            if self
                .joined
                .as_ref()
                .is_some_and(|joined| *joined != network)
            {
                output::arguments(format_args!(
                    "NETWORK adapter {} joined another network: asking for an address there\n",
                    link.device.location()
                ));
                self.stack.renew();
            }
            self.joined = Some(network);
        }
        up
    }

    /// Whether a request waits for the link and its address
    /// (`network_link::LinkWait`): a Wi-Fi link's, or an adapter's the
    /// network moved to. The wired adapter it opened on is asked at once, as
    /// it always was.
    fn waits(&self) -> bool {
        self.wireless || self.moved
    }

    /// Whether a request can go out now.
    fn ready(&mut self) -> bool {
        self.look() && (!self.waits() || self.stack.addressed())
    }

    /// How long a request that waits gives the link: its carrier's wait,
    /// and DHCP's too once it is up.
    fn patience_ms(&mut self) -> u64 {
        if !self.waits() {
            return 0;
        }
        let address = match self.up {
            true => stela_runtime::net::stack::DHCP_WAIT_US,
            false => 0,
        };
        self.stack
            .link_mut()
            .carrier_wait_us()
            .saturating_add(address)
            / 1000
    }

    /// Why a request that waited in vain failed.
    fn missing(&self) -> NetError {
        match self.up {
            true => NetError::Dhcp("no address since the link came up"),
            false => NetError::NoCarrier,
        }
    }

    /// The search's last word, given once.
    fn take_search(&mut self) -> Search {
        match self.search {
            Search::Asked => Search::Asked,
            _ => core::mem::take(&mut self.search),
        }
    }

    /// Move to another started adapter that has a link: one macOS's network
    /// holds, which the installer needs none of, else one this network left
    /// (a Wi-Fi chip may join again). DHCP goes on as the network is polled.
    /// Whether it moved; never while a transfer is open.
    fn move_on(&mut self, guest: Option<&mut GuestNetwork>) -> bool {
        let mut seed = [0u8; 8];
        if self.transfers != 0 || crate::random::fill(&mut seed).is_err() {
            return false;
        }
        let Some(link) = guest
            .and_then(GuestNetwork::lend)
            .or_else(|| self.take_left())
        else {
            return false;
        };
        let wireless = link.device.wireless();
        let location = String::from(link.device.location());
        let ticking = Ticking {
            clock: self.clock,
            cut: Rc::new(network_link::Cut::new(false, 0)),
        };
        let mut stack = match Stack::new(link, ticking, u64::from_le_bytes(seed)) {
            Ok(stack) => stack,
            Err(error) => {
                output::arguments(format_args!(
                    "NETWORK adapter {location} not taken: {error}\n"
                ));
                return false;
            }
        };
        if let Err(error) = self.fixed.set(&mut stack) {
            output::arguments(format_args!(
                "NETWORK adapter {location} not taken: {error}\n"
            ));
            self.left.push(stack.into_link());
            return false;
        }
        let mut old = core::mem::replace(&mut self.stack, stack).into_link();
        let state = old
            .diagnostic_now()
            .flatten()
            .unwrap_or_else(|| String::from("-"));
        output::arguments(format_args!(
            "NETWORK moved to adapter {location} from {}, whose link did not come back: {state}\n",
            old.device.location()
        ));
        self.left.push(old);
        self.description = format!("adapter {location}");
        (self.wireless, self.moved) = (wireless, true);
        // Its link is looked at, and logged, at the next service.
        (self.up, self.looked) = (false, 0);
        (self.joined, self.failing) = (None, None);
        true
    }

    /// An adapter this network left that has a link now, or is a Wi-Fi chip.
    fn take_left(&mut self) -> Option<RootLink> {
        let index = self
            .left
            .iter_mut()
            .position(|link| link.device.wireless() || link.carrier_now() == Some(true))?;
        Some(self.left.remove(index))
    }

    /// The link, its address, its frames and the adapter's own state, for a
    /// request that was refused.
    fn log_state(&mut self, when: &str) {
        let (up, addressed) = (self.up, self.stack.addressed());
        let link = self.stack.link_mut();
        let state = link
            .diagnostic_now()
            .flatten()
            .unwrap_or_else(|| String::from("-"));
        output::arguments(format_args!(
            "NETWORK adapter {} {when}: link={} address={addressed} frames sent={} received={} state: {state}\n",
            link.device.location(),
            if up { "up" } else { "down" },
            link.frames.sent.get(),
            link.frames.received.get()
        ));
    }

    /// The adapter's slowest step of its own since the last call
    /// (`Link::slowest_step`), for a service turn that ran long.
    pub fn slowest_step(&mut self) -> Option<(&'static str, u64)> {
        self.stack.link_mut().device.slowest_step()
    }

    /// The connectivity check's POST (`--network-check`), waiting for its
    /// response. Redirects keep the full resulting URL and can never
    /// downgrade an HTTPS hop.
    #[cfg(feature = "diagnostics")]
    pub fn post_url(
        &mut self,
        url: &str,
        headers: &[(&str, &str)],
        content_type: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, NetError> {
        let result = self
            .stack
            .post_url(url, headers, content_type, body, self.security.clone());
        match &result {
            Ok(reply) => output::arguments(format_args!(
                "NETWORK POST {url} sent={} received={}\n",
                body.len(),
                reply.len()
            )),
            Err(error) => output::arguments(format_args!("NETWORK POST {url} refused: {error}\n")),
        }
        result
    }

    /// Starts a POST without waiting ([`Self::read_post`]).
    pub fn open_post(
        &mut self,
        url: &str,
        headers: &[(&str, &str)],
        content_type: &str,
        body: &[u8],
    ) -> Result<HttpPost, NetError> {
        self.polled = output::now();
        self.stack
            .open_post(url, headers, content_type, body, self.security.clone())
            .inspect(|_| self.transfers += 1)
            .inspect_err(|error| {
                output::arguments(format_args!(
                    "NETWORK POST {url} refused: {error}
"
                ))
            })
    }

    /// The POST's response body once it has arrived, `None` while it is on
    /// its way.
    pub fn read_post(&mut self, post: &mut HttpPost) -> Result<Option<Vec<u8>>, NetError> {
        self.polled = output::now();
        let result = self.stack.read_post(post);
        let url = post.url();
        match &result {
            Ok(Some(reply)) => output::arguments(format_args!(
                "NETWORK POST {url} sent={} received={}
",
                post.sent(),
                reply.len()
            )),
            Ok(None) => {}
            Err(error) => output::arguments(format_args!(
                "NETWORK POST {url} refused: {error}
"
            )),
        }
        result
    }

    pub fn close_post(&mut self, post: HttpPost) {
        self.transfers = self.transfers.saturating_sub(1);
        self.stack.close_post(post);
    }

    pub fn check_url(&self, url: &str) -> Result<(), NetError> {
        let destination = stela_runtime::net::http::Url::parse(url).map_err(NetError::Url)?;
        if destination.scheme == stela_runtime::net::http::Scheme::Https {
            self.security
                .as_ref()
                .map_err(|error| NetError::TlsUnavailable(*error))?;
        }
        Ok(())
    }
    pub fn download(
        &mut self,
        url: &str,
        first: u64,
        last: u64,
        etag: &str,
    ) -> Result<HttpTransfer, NetError> {
        self.polled = output::now();
        self.stack
            .open_http(
                url,
                HttpRequest::range(first, last, Some(etag)),
                DOWNLOAD_BUFFER,
                self.security.clone(),
            )
            .inspect(|_| self.transfers += 1)
    }
    pub fn read_download(
        &mut self,
        transfer: &mut HttpTransfer,
        take: impl FnMut(&[u8], bool) -> Result<bool, NetError>,
    ) -> Result<bool, NetError> {
        self.polled = output::now();
        self.stack.read_http(transfer, take)
    }
    pub fn close_download(&mut self, transfer: HttpTransfer) {
        self.transfers = self.transfers.saturating_sub(1);
        self.stack.close_http(transfer);
    }

    /// What a download's connection and the adapter's frame counts say as
    /// it fails (`Stack::describe_http`): a connection that never opened,
    /// one that carried bytes and stopped, and an adapter that received no
    /// frame at all are told apart.
    pub fn download_state(&mut self, transfer: &HttpTransfer) -> String {
        let state = self.stack.describe_http(transfer);
        let frames = &self.stack.link_mut().frames;
        format!(
            "{state} frames sent={} received={}",
            frames.sent.get(),
            frames.received.get()
        )
    }

    pub fn close(&mut self, transfer: Transfer) {
        self.transfers = self.transfers.saturating_sub(1);
        self.stack.close(transfer);
    }

    /// The frames the adapter sent and received since it opened, for a
    /// wait that hears nothing: a receive path that stopped is told apart
    /// from a server that is silent.
    pub fn frames(&mut self) -> (u64, u64) {
        let frames = &self.stack.link_mut().frames;
        (frames.sent.get(), frames.received.get())
    }

    /// The adapter's own state line (`Link::diagnostic`), where its driver
    /// keeps one.
    pub fn diagnostic(&mut self) -> Option<String> {
        self.stack.link_mut().diagnostic()
    }

    /// Waits up to `micros` for the adapter's next frame (`Stack::wait`).
    pub fn wait(&mut self, micros: u64) -> Result<(), NetError> {
        self.stack.wait(micros)
    }

    /// The stack's DHCP and DNS lines since the last call
    /// (`Stack::take_notes`): a lease lost and got back, a lookup that
    /// failed and what its cached address was.
    pub fn take_notes(&mut self) -> Vec<String> {
        self.stack.take_notes()
    }

    /// Opens one opaque TCP stream for the restore reverse proxy.
    pub fn connect(&mut self, host: &str, port: u16) -> Result<Transfer, NetError> {
        self.polled = output::now();
        self.stack
            .open_raw(host, port, RELAY_BUFFER)
            .inspect(|_| self.transfers += 1)
    }

    /// Sends caller-kept opaque bytes, returning zero under backpressure.
    pub fn relay_write(
        &mut self,
        transfer: &mut Transfer,
        bytes: &[u8],
    ) -> Result<usize, NetError> {
        self.polled = output::now();
        self.stack.write(transfer, bytes)
    }

    /// Receives opaque bytes. `take` owns framing and reports when the remote
    /// close has completed the relay.
    pub fn relay_read(
        &mut self,
        transfer: &mut Transfer,
        take: impl FnMut(&[u8], bool) -> Result<bool, NetError>,
    ) -> Result<bool, NetError> {
        self.polled = output::now();
        self.stack.read(transfer, take)
    }
}

impl Fixed {
    fn set(&self, stack: &mut Stack<RootLink, Ticking>) -> Result<(), NetError> {
        if let Some(ipv4) = self.ipv4 {
            stack.set_ipv4(ipv4.address, ipv4.prefix, self.gateway)?;
        }
        if !self.dns.is_empty() {
            stack.set_dns(&self.dns)?;
        }
        Ok(())
    }
}

/// The host network, shared by the signing transport and a remote install
/// image; only the service reaches it, which one core at a time holds, so a
/// borrow never overlaps another.
#[derive(Clone)]
pub struct Shared(pub Rc<RefCell<HostNetwork>>);

/// The restore client's way to Apple's signing service (TSS): one POST
/// at a time, moved along by each host service without waiting, so no
/// guest processor stalls while Apple answers. A transient failure is asked
/// again after a pause ([`Backoff`]), waited out across service steps. A
/// Wi-Fi link that dropped gets the time to join again first, polled by
/// [`HostNetwork::keep`], and then another adapter is looked for
/// ([`LinkWait`]): the pauses alone end before a join does.
pub struct Signing {
    network: Shared,
    /// The POST in flight and the body it sends.
    exchange: Option<(Vec<u8>, HttpPost)>,
    /// The body whose last attempt failed, and when it is tried again.
    retry: Option<(Vec<u8>, Backoff)>,
    /// The request's wait for the network's link.
    link: LinkWait,
    /// Whether the adapter's state was logged for this request's first
    /// refusal or wait.
    described: bool,
    /// The counter origin of the retry clock.
    origin: u64,
    /// Whether a request has gone to the network yet (said once on serial).
    announced: bool,
}

impl Signing {
    pub fn new(network: Shared) -> Self {
        Self {
            network,
            exchange: None,
            retry: None,
            link: LinkWait::default(),
            described: false,
            origin: output::now(),
            announced: false,
        }
    }
}

/// After a failed attempt at `body`: keep it for a later attempt when the
/// failure is transient and attempts remain, else the failure.
fn retry_after(
    retry: &mut Option<(Vec<u8>, Backoff)>,
    body: &[u8],
    error: NetError,
    now_ms: u64,
) -> stela_runtime::restore::Result<Option<Vec<u8>>> {
    let mut backoff = match retry.take() {
        Some((sent, backoff)) if sent == body => backoff,
        _ => Backoff::new(),
    };
    let attempt = backoff.attempt();
    match backoff.failed(&error, now_ms) {
        Some(wait) => {
            output::arguments(format_args!(
                "TSS RETRY attempt={attempt} next_in_ms={wait}: {error}\n"
            ));
            *retry = Some((body.to_vec(), backoff));
            Ok(None)
        }
        None => Err(stela_runtime::restore::Error::Transport(refuse!(
            "signing request after {attempts} attempts: {error}",
            attempts = attempt as usize,
            %error
        ))),
    }
}

/// After `network` refused an attempt at `body` with `error`, the first time
/// with the adapter's state: a request whose link went is made again once
/// the link is back, a few times without counting ([`LinkWait::forgive`]);
/// any other as [`retry_after`] says.
fn refused(
    network: &mut HostNetwork,
    link: &mut LinkWait,
    described: &mut bool,
    retry: &mut Option<(Vec<u8>, Backoff)>,
    body: &[u8],
    error: NetError,
    now_ms: u64,
) -> stela_runtime::restore::Result<Option<Vec<u8>>> {
    // The link as it is now, not at its last look.
    network.looked = 0;
    let up = network.look();
    if !core::mem::replace(described, true) {
        network.log_state("at the first refused signing request");
    }
    let dropped = !up || error == NetError::NoCarrier;
    if network.waits() && dropped && error.retryable() && link.forgive() {
        output::arguments(format_args!(
            "TSS WAIT the link went during the request, made again once it is back: {error}\n"
        ));
        return Ok(None);
    }
    retry_after(retry, body, error, now_ms)
}

impl stela_runtime::restore::tss::Transport for Signing {
    fn exchange(
        &mut self,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        content_type: &str,
        body: &[u8],
    ) -> stela_runtime::restore::Result<Option<Vec<u8>>> {
        let now_ms = output::millis_since(self.origin);
        let mut network = self.network.0.borrow_mut();
        if let Some((sent, _)) = &self.exchange
            && sent != body
        {
            let (_, post) = self.exchange.take().unwrap();
            network.close_post(post);
        }
        if let Some((sent, backoff)) = &self.retry {
            if sent != body {
                self.retry = None;
                self.link = LinkWait::default();
                self.described = false;
            } else if !backoff.ready(now_ms) {
                return Ok(None);
            }
        }
        // The wired adapter the network opened on is asked first, and left
        // for another only after that failed with its link down.
        let waits = network.waits();
        if self.exchange.is_none() && (waits || self.retry.is_some()) {
            let ready = network.ready();
            let patience = network.patience_ms();
            let search = network.take_search();
            match self.link.step(now_ms, ready, patience, search) {
                LinkStep::Go => {}
                LinkStep::Wait => {
                    if !core::mem::replace(&mut self.described, true) {
                        network.log_state("not ready for a signing request, which waits for it");
                    }
                    return Ok(None);
                }
                LinkStep::Search => {
                    network.search = Search::Asked;
                    return Ok(None);
                }
                LinkStep::Fail if !waits => {}
                LinkStep::Fail => {
                    return retry_after(&mut self.retry, body, network.missing(), now_ms);
                }
            }
        }
        let (_, post) = match &mut self.exchange {
            Some(exchange) => exchange,
            None => {
                if !self.announced {
                    self.announced = true;
                    output::arguments(format_args!(
                        "TSS NETWORK a signing request the USB does not answer goes to {host} with this machine's ECID, the restore's nonces and its component hashes\n"
                    ));
                }
                let url = format!("http://{host}{path}");
                match network.open_post(&url, headers, content_type, body) {
                    Ok(post) => self.exchange.insert((body.to_vec(), post)),
                    Err(error) => {
                        return refused(
                            &mut network,
                            &mut self.link,
                            &mut self.described,
                            &mut self.retry,
                            body,
                            error,
                            now_ms,
                        );
                    }
                }
            }
        };
        let result = network.read_post(post);
        if let Ok(None) = result {
            return Ok(None);
        }
        let (_, post) = self.exchange.take().unwrap();
        network.close_post(post);
        match result {
            Err(error) => refused(
                &mut network,
                &mut self.link,
                &mut self.described,
                &mut self.retry,
                body,
                error,
                now_ms,
            ),
            answer => {
                self.retry = None;
                self.link = LinkWait::default();
                self.described = false;
                answer.map_err(|error| {
                    stela_runtime::restore::Error::Transport(refuse!(
                        "signing request: {error}",
                        %error
                    ))
                })
            }
        }
    }
}

/// The signing transport when the host network did not open: every request
/// is refused with the reason, so a restore stops at its first signing
/// request.
pub struct Offline(pub Refusal);

impl stela_runtime::restore::tss::Transport for Offline {
    fn exchange(
        &mut self,
        host: &str,
        path: &str,
        _headers: &[(&str, &str)],
        _content_type: &str,
        _body: &[u8],
    ) -> stela_runtime::restore::Result<Option<Vec<u8>>> {
        Err(stela_runtime::restore::Error::Transport(
            refuse!("no host network for http://{host}{path}", host, path).because(self.0.clone()),
        ))
    }
}

/// A started wired adapter macOS's network may move to ([`GuestNetwork`]).
struct Spare {
    link: RootLink,
    /// Since when its carrier has been up, in ms from the guest network's
    /// opening; none while down.
    up_since: Option<u64>,
    /// Whether it refused the guest's station address: it is not tried
    /// again.
    refused: bool,
}

/// The guest's USB Ethernet adapter bridged to a host adapter of its own
/// (`--guest-network`). The adapter keeps the host adapter's station
/// address, so the guest is that adapter on the host's network and the
/// adapter needs no promiscuous mode. Frames move between engine slices.
///
/// The other started wired adapters whose drivers can take another station
/// address stay started as spares: while the host adapter has no carrier
/// and one of them has a link that held, macOS moves to it, which takes the
/// guest's address (`network_link::guest_switch`). A 0.6.0 boot kept the
/// adapter chosen at the start, with or without a link, for the whole boot.
pub struct GuestNetwork {
    link: RootLink,
    /// The guest's station address: the first host adapter's, which a
    /// spare takes when macOS moves to it.
    guest_mac: Mac,
    spares: Vec<Spare>,
    /// Since when the host adapter's carrier has been down, and up, in ms
    /// from [`Self::opened`]; it counts as down from the opening.
    down_since: Option<u64>,
    up_since: Option<u64>,
    /// Whether this link's wired network was recorded for the next boot's
    /// menu, once it held (`network_link::WIRED_STEADY_MS`).
    wired_recorded: bool,
    up: Option<bool>,
    /// The guest adapter's counters at the last status, for [`Self::report`].
    counters: stela_soc::machine::UsbNetworkCounters,
    /// The first link refusal, reported once.
    refused: bool,
    /// Frames read from the host adapter that the guest's receive queue
    /// had no room for yet, delivered first at the next turn.
    received: alloc::collections::VecDeque<Vec<u8>>,
    /// Frames the guest sent that found the host adapter's transmit ring
    /// full, sent first at the next turn; the guest's own queue holds the
    /// rest meanwhile.
    unsent: alloc::collections::VecDeque<Vec<u8>>,
    /// Whether the adapter's receive signal was pointed at
    /// [`set_receive_core`]'s core, which the first link up does.
    retargeted: bool,
    /// Reports since the host adapter's state was last logged for a guest
    /// that sends and receives nothing ([`Self::report`]).
    silent_reports: u32,
    /// Reports while the guest's traffic flowed ([`Self::report_state_while_up`]).
    state_reports: u32,
    /// The host adapter's carrier when last looked at, `None` before the
    /// first look ([`Self::carrier`]).
    carrier: Option<bool>,
    /// When the carrier was last looked at (`output::now`).
    carrier_checked: u64,
    /// The host adapter's longest step of its own since the last carrier
    /// change ([`Self::slowest_step`]).
    longest_step: Option<(&'static str, u64)>,
    /// Counts of the guest's lookups, HTTPS and TLS traffic and clock,
    /// for Apple's services apart ([`Self::report`]).
    facts: stela_runtime::net::facts::Facts,
    /// The guest's frames by kind, its lease and what it asked for
    /// ([`Self::report`]).
    kinds: stela_runtime::net::facts::kinds::Kinds,
    /// How fast they went and what they waited for ([`Self::report`]).
    pace: stela_runtime::net::facts::pace::Pace,
    /// Reports since the facts line was last looked at.
    facts_reports: u32,
    /// The guest's own DHCP exchange while unanswered, with what the host
    /// adapter received meanwhile ([`Self::report`]).
    dhcp: stela_runtime::net::stack::dhcp::GuestDhcp,
    /// When the guest network opened (`output::now`), the DHCP window's
    /// clock.
    opened: u64,
    /// What the guest's native Wi-Fi chip, when the board presents it, was
    /// given of the host adapter and asked of it ([`Self::serve_wifi`]).
    wifi: GuestWifi,
}

/// The host adapter's side of the guest's native Wi-Fi chip
/// (`stela_soc::bcm4387::host`).
#[derive(Default)]
struct GuestWifi {
    /// The adapter's scan count when its list was last copied, and the list.
    generation: u64,
    scan: Vec<stela_drivers::net::Scanned>,
    /// What the chip asked of the adapter that waits for the host drivers.
    commands: alloc::collections::VecDeque<stela_soc::bcm4387::host::HostCommand>,
    /// What the adapter's latest join came to, until the chip is served.
    join: Option<stela_drivers::net::Join>,
    /// The board presents the chip.
    native: bool,
    /// Since when, in ms from the guest network's opening, the radio joins
    /// the network macOS asked for last; none once that failed.
    trying: Option<u64>,
    /// The radio joins nothing ([`GuestNetwork::serve_radio`]).
    held: bool,
}

/// How long the radio may take for a join macOS asked for while a cable
/// carries its network: past the chip's own wait for it
/// (`stela_soc::bcm4387::host::JOIN_WAIT_MS`).
const RADIO_JOIN_MS: u64 = 20_000;

/// Reports between two host adapter state lines while the guest receives
/// nothing: one a minute at the ten-second report.
const SILENT_REPORTS: u32 = 6;

/// Why the guest has no network adapter, with what each host adapter is
/// and why it is not the guest's ([`guest_absent`]), and the reports since
/// the line was last logged ([`report_absent`]).
static ABSENT: output::Global<Option<(String, u32)>> = output::Global(RefCell::new(None));

/// One host adapter's part of the guest-less line: `what` it is (its
/// location and chip, or the probe's own line for one that did not start)
/// and its `state`.
pub(super) fn adapter_account(what: &str, state: &str) -> String {
    format!("{what} ({state})")
}

/// Keep, for [`report_absent`], that the guest has no network adapter:
/// `why` (the refusal, or that the guest network is off) and the host's
/// adapters as [`adapter_account`] gives them.
pub(super) fn guest_absent(why: &str, adapters: &[String]) {
    let adapters = match adapters.is_empty() {
        true => String::from("none found"),
        false => adapters.join("; "),
    };
    let line = guest_absent_line(why, &adapters);
    if let Ok(mut absent) = ABSENT.0.try_borrow_mut() {
        *absent = Some((line, 0));
    }
}

fn guest_absent_line(why: &str, adapters: &str) -> String {
    format!("GUEST NETWORK none: {why}; host adapters: {adapters}\n")
}

/// The beat report's line for a guest without a network adapter, once a
/// minute: a log that kept no early lines still says why macOS has no
/// network and what the host's adapters were, where it said nothing after
/// the start.
pub(super) fn report_absent() {
    let Ok(mut absent) = ABSENT.0.try_borrow_mut() else {
        return;
    };
    if let Some((line, reports)) = absent.as_mut() {
        if reports.is_multiple_of(SILENT_REPORTS) {
            output::arguments(format_args!("{line}"));
        }
        *reports = reports.wrapping_add(1);
    }
}

/// How often the host adapter's carrier is looked at for the guest's link.
const CARRIER_MILLIS: u64 = 100;

/// Where each network this boot may join is set, by name: the `--wifi` one
/// and each usable saved one (`wifi_prompt::Which`), so the boot's record
/// of a join names the network by that alone. Set once before any adapter
/// starts; the names never reach the log.
static NETWORKS: output::Global<Vec<(Vec<u8>, stela_boot_core::wifi_prompt::Which)>> =
    output::Global(core::cell::RefCell::new(Vec::new()));

/// Keep where `configured` (`--wifi`) and each of `saved`, in the file's
/// order, are set; a saved network that repeats an earlier name is that one.
pub(super) fn remember_networks<'a>(
    configured: Option<&[u8]>,
    saved: impl Iterator<Item = &'a [u8]>,
) {
    use stela_boot_core::wifi_prompt::Which;
    let Ok(mut networks) = NETWORKS.0.try_borrow_mut() else {
        return;
    };
    networks.clear();
    if let Some(ssid) = configured {
        networks.push((ssid.to_vec(), Which::Configured));
    }
    for (index, ssid) in saved.enumerate() {
        if !networks.iter().any(|(known, _)| known == ssid) {
            networks.push((ssid.to_vec(), Which::Saved(index + 1)));
        }
    }
}

/// The boot's record of `join`, naming the network only by where it is set;
/// none for a network not set here.
fn record(join: &stela_drivers::net::Join) -> Option<stela_boot_core::wifi_prompt::Record> {
    use stela_boot_core::wifi_prompt::{Cause, Record};
    use stela_drivers::net::Join;
    let ssid = join.ssid();
    let networks = NETWORKS.0.try_borrow().ok()?;
    let which = networks
        .iter()
        .find(|(known, _)| known == ssid)
        .map(|(_, which)| *which)?;
    Some(match join {
        Join::Joined { .. } => Record::Joined(which),
        Join::WrongPassword { .. } => Record::Failed(which, Cause::Password),
        Join::NotInRange { .. } => Record::Failed(which, Cause::Range),
        // Only a join macOS's own menu asked for fails so; the menu has no
        // record of it.
        Join::Failed { .. } => return None,
    })
}

/// The APIC ID of the core the guest network's receive signal goes to once
/// the guest's link is up ([`set_receive_core`]); none past 254.
static RECEIVE_CORE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);

/// Send the guest network's receive signal (`host::network_signal`) to the
/// core with APIC ID `apic` from the guest's first link up: by then every PE
/// runs, and a core whose PE mostly waits serves the frames at once, where
/// the boot PE takes the signal only between its slices.
pub(super) fn set_receive_core(apic: u64) {
    RECEIVE_CORE.store(apic, core::sync::atomic::Ordering::Relaxed);
}

/// Frames read from the host adapter in one service turn at most, outside
/// the devices' lock: the rest wait in the adapter's ring.
const RECEIVE_BURST: usize = 256;

/// How long a Wi-Fi chip chosen for a network may take to name its station
/// address: Intel's reads it from its NVM once its firmware is alive (2 s
/// at most), which polling its link drives.
const STATION_WAIT_MILLIS: u64 = 10_000;

/// How often the station-address wait asks the adapter for its diagnostic,
/// whose bring-up phase ends the wait early once it failed.
const STATION_DIAGNOSTIC_MILLIS: u64 = 100;

/// Whether `link` has a usable unicast station address, a Wi-Fi chip's link
/// being driven up to [`STATION_WAIT_MILLIS`] for one, and stopped early
/// once its bring-up says it failed; `who` begins each line it logs
/// ("NETWORK" or "GUEST NETWORK"). The wait is here, where a network takes
/// the adapter, not in its driver's attach, so starting the PC's devices
/// never waits on a Wi-Fi chip's firmware (rqffael, PR #48). On a laptop
/// with no cable and a Wi-Fi network configured, 0.6.1 gave macOS an Intel
/// AX200's all-zero address, read before its firmware ran, and stopped at
/// "Setting up the Mac's hardware" ("the USB Ethernet address must be a
/// unicast address"); the host network's stack takes the address once, when
/// it is made, so it waits too.
fn station_address(link: &mut RootLink, who: &str) -> bool {
    if link.mac().is_valid() {
        return true;
    }
    let start = output::now();
    if link.device.wireless() {
        let mut asked = start;
        while output::millis_since(start) < STATION_WAIT_MILLIS {
            let _ = link.carrier_now();
            if link.mac().is_valid() {
                output::arguments(format_args!(
                    "{who} adapter {} named its station address after {} ms\n",
                    link.device.location(),
                    output::millis_since(start)
                ));
                // An Intel CNVi chip says how late its first poll came and
                // what failed first, if it took more than one start.
                if let Some(state) = Link::diagnostic(link)
                    && state.contains("first_failure=")
                {
                    output::arguments(format_args!(
                        "{who} adapter {} state: {state}\n",
                        link.device.location()
                    ));
                }
                return true;
            }
            if output::millis_since(asked) >= STATION_DIAGNOSTIC_MILLIS {
                asked = output::now();
                if link
                    .diagnostic_now()
                    .flatten()
                    .is_some_and(|state| state.contains("phase=Failed"))
                {
                    break;
                }
            }
            core::hint::spin_loop();
        }
    }
    output::arguments(format_args!(
        "{who} adapter {} has no usable station address after {} ms: not used\n",
        link.device.location(),
        output::millis_since(start)
    ));
    if let Some(state) = Link::diagnostic(link) {
        output::arguments(format_args!(
            "{who} adapter {} state: {state}\n",
            link.device.location()
        ));
    }
    false
}

/// The station address of macOS's port on a PC without an adapter: a
/// locally administered one made from the Mac's `ecid`, so every start gives
/// macOS the same port and it keeps its settings for it.
pub(super) fn unplugged_station(ecid: Option<u64>) -> Mac {
    let mixed = ecid
        .unwrap_or(0x0053_7461_6d62_6861)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let [.., a, b, c, d, e] = mixed.to_be_bytes().map(|byte| byte);
    Mac([0x02, a, b, c, d, e])
}

/// The USB network adapters `links` started while macOS runs: spares of its
/// network, or let go where macOS was started without one.
pub(super) fn arrived(network: Option<&mut GuestNetwork>, links: Vec<Adapter>, root: u64) {
    match network {
        Some(network) => links.into_iter().for_each(|link| network.add_spare(link)),
        None => {
            output::arguments(format_args!(
                "GUEST NETWORK none in this start: a network adapter plugged in now is used from \
                 the next one\n"
            ));
            in_loader_root(root, || drop(links));
        }
    }
}

impl GuestNetwork {
    /// The first adapter left in `links` with carrier now; else, with a
    /// Wi-Fi network configured or saved, the first Wi-Fi adapter; else the
    /// first iPhone that has opened its tethering link (its carrier is down
    /// until its first carrier answer; one plugged in only to charge never
    /// opens it, and is neither preferred nor waited for); else the first
    /// one left (`network_link::usable_guest_adapter`),
    /// among those with a usable station address ([`station_address`]). The mount's own client, when it
    /// runs, has taken its adapter first ([`HostNetwork::open`]), so the
    /// guest never takes the only adapter with a cable from an install.
    /// `ssid` is the configured Wi-Fi network's name, hidden in what a Wi-Fi
    /// adapter's link says. The wired adapters left that can take the
    /// guest's station address are taken from `links` as spares
    /// ([`Self::carrier`]); the rest stay there, to be stopped. A Wi-Fi
    /// chip that only scans (`scan_only`: no network was set, so macOS's own
    /// Wi-Fi menu joins one) is taken as one with a network is: a wired
    /// adapter with a link, waited for where needed
    /// (`network_link::wired_wait`), comes first, and an empty port does
    /// not, which left a laptop with one without a Wi-Fi menu.
    pub fn open(links: &mut Links, ssid: Option<&str>, scan_only: bool) -> Result<Self> {
        if links.devices.is_empty() {
            return Err(refuse!(
                "the guest network needs a host network adapter of its own; none is left"
            ));
        }
        let mut carriers = links.carriers();
        let wireless: Vec<bool> = links
            .devices
            .iter()
            .map(|device| device.wireless())
            .collect();
        // An iPhone only charging is not waited for: its link never comes.
        let unawaited: Vec<bool> = links
            .devices
            .iter()
            .map(|device| device.unawaited() || device.idle_phone())
            .collect();
        if scan_only && network_link::wired_wait(&carriers, &wireless, &unawaited) {
            let start = output::now();
            while !carriers.contains(&true)
                && output::millis_since(start) < network_link::WIRED_WAIT_MS
            {
                core::hint::spin_loop();
                carriers = links.carriers();
            }
            output::arguments(format_args!(
                "GUEST NETWORK no Wi-Fi network set: {} after {} ms\n",
                match carriers.contains(&true) {
                    true => "a wired link came up, and macOS uses it",
                    false => "no wired link, so macOS gets the Wi-Fi chip",
                },
                output::millis_since(start)
            ));
        }
        // Only an iPhone that opened its tethering link is preferred: with
        // tethering on for every boot, a phone plugged in to charge must
        // not take macOS's network from an Ethernet port without a cable.
        let iphone: Vec<bool> = links
            .devices
            .iter()
            .map(|device| matches!(device, Adapter::UsbIphone(_)) && !device.idle_phone())
            .collect();
        // A saved network counts as configured too: with no cable, macOS's
        // network goes to the Wi-Fi chip that joins it, where 0.6.1 gave it
        // the first adapter, an Ethernet port with no link.
        let wifi_configured = scan_only
            || ssid.is_some()
            || NETWORKS
                .0
                .try_borrow()
                .is_ok_and(|networks| !networks.is_empty());
        // The guest's USB Ethernet adapter takes the host adapter's station
        // address, so an adapter without a usable one is put back and the
        // next is chosen; with none left, macOS starts without a network.
        let mut usable = alloc::vec![true; links.devices.len()];
        let link = loop {
            let Some(index) = network_link::usable_guest_adapter(
                &carriers,
                &wireless,
                &iphone,
                &usable,
                wifi_configured,
            ) else {
                return Err(refuse!(
                    "the guest network needs a host network adapter with a station address; \
                     none left has one"
                ));
            };
            let mut link = RootLink::new(links.devices.remove(index), links.root, ssid);
            if station_address(&mut link, "GUEST NETWORK") {
                break link;
            }
            links.devices.insert(index, link.into_device());
            usable[index] = false;
        };
        output::arguments(format_args!(
            "GUEST NETWORK adapter {} mac={}\n",
            link.device.location(),
            stela_contracts::masked::Mac(&link.mac().0)
        ));
        super::ident::set(
            super::ident::Kind::Network,
            format_args!("{}", link.device.location()),
        );
        let mut spares = Vec::new();
        let mut at = 0;
        while at < links.devices.len() {
            let candidate = &links.devices[at];
            if candidate.wireless() || !candidate.adopts_station() {
                at += 1;
                continue;
            }
            let spare = links.devices.remove(at);
            output::arguments(format_args!(
                "GUEST NETWORK spare adapter {} kept started: macOS moves to it while its own has no link\n",
                spare.location()
            ));
            spares.push(Spare {
                link: RootLink::new(spare, links.root, None),
                up_since: None,
                refused: false,
            });
        }
        Ok(Self::over(link, spares))
    }

    /// The guest network over `link`, whose station address macOS gets.
    fn over(link: RootLink, spares: Vec<Spare>) -> Self {
        let guest_mac = link.mac();
        Self {
            link,
            guest_mac,
            spares,
            down_since: Some(0),
            up_since: None,
            wired_recorded: false,
            up: None,
            counters: Default::default(),
            refused: false,
            received: alloc::collections::VecDeque::new(),
            unsent: alloc::collections::VecDeque::new(),
            retargeted: false,
            silent_reports: 0,
            state_reports: 0,
            carrier: None,
            carrier_checked: 0,
            longest_step: None,
            facts: Default::default(),
            kinds: Default::default(),
            pace: Default::default(),
            facts_reports: 0,
            dhcp: Default::default(),
            opened: output::now(),
            wifi: GuestWifi::default(),
        }
    }

    pub fn mac(&self) -> Mac {
        self.guest_mac
    }

    /// Whether the host adapter is a Wi-Fi chip, which gives macOS its own
    /// Wi-Fi hardware by default (`stela_boot_core::wifi_native`).
    pub fn wireless(&self) -> bool {
        self.link.device.wireless()
    }

    /// The guest network of a PC whose start found no adapter for it: macOS
    /// sees an Ethernet port with no cable, at `mac`, which a phone's USB
    /// tethering or a USB adapter started later carries
    /// ([`Self::add_spare`]). Without it such a boot had no network at all
    /// until the next one, whatever was plugged in.
    pub fn unplugged(mac: Mac, root: u64) -> Self {
        output::arguments(format_args!(
            "GUEST NETWORK macOS has an Ethernet port with no link: a phone's USB tethering turned \
             on while macOS runs connects it\n"
        ));
        Self::over(
            RootLink::new(Adapter::Absent(Absent(mac)), root, None),
            Vec::new(),
        )
    }

    /// Whether the PC has no network adapter at all ([`Self::unplugged`]).
    pub fn absent(&self) -> bool {
        matches!(*self.link.device, Adapter::Absent(_)) && self.spares.is_empty()
    }

    /// A USB network adapter that started while macOS runs becomes a spare:
    /// macOS moves to it once its own adapter has no link
    /// ([`Self::carrier`]), and stays on it while it has one.
    pub fn add_spare(&mut self, device: Adapter) {
        let link = RootLink::new(device, self.link.root, None);
        if !link.device.adopts_station() {
            output::arguments(format_args!(
                "GUEST NETWORK adapter {} cannot take macOS's network address: it is used from the \
                 next start\n",
                link.device.location()
            ));
            return;
        }
        output::arguments(format_args!(
            "GUEST NETWORK adapter {} joined while macOS runs: macOS moves to it while its own has \
             no link\n",
            link.device.location()
        ));
        self.spares.push(Spare {
            link,
            up_since: None,
            refused: false,
        });
    }

    /// A wired adapter with a link, for the install's own network whose
    /// link did not come back ([`HostNetwork::move_on`]): a spare, else
    /// macOS's own, which leaves macOS a port with no cable. The installer
    /// macOS runs then asks for its signatures through the host alone. None
    /// while another processor is inside the host drivers.
    fn lend(&mut self) -> Option<RootLink> {
        let wired_up =
            |link: &mut RootLink| !link.device.wireless() && link.carrier_now() == Some(true);
        if let Some(index) = self
            .spares
            .iter_mut()
            .position(|spare| wired_up(&mut spare.link))
        {
            return Some(self.spares.remove(index).link);
        }
        if !wired_up(&mut self.link) {
            return None;
        }
        let port = RootLink::new(
            Adapter::Absent(Absent(self.guest_mac)),
            self.link.root,
            None,
        );
        let link = core::mem::replace(&mut self.link, port);
        output::arguments(format_args!(
            "GUEST NETWORK host adapter {} given to the install's own network\n",
            link.device.location()
        ));
        // The port's carrier is looked at, and logged, at the next turn.
        self.carrier = None;
        self.down_since = Some(output::millis_since(self.opened));
        self.up_since = None;
        self.longest_step = None;
        self.unsent.clear();
        Some(link)
    }

    /// Serve the guest's native Wi-Fi chip, when the board presents it,
    /// from the host adapter (`AppleDevices::wlan_serve`): its address,
    /// link, association and scan list, the list copied only when a new
    /// scan ended. What the chip asks of the adapter is carried out here,
    /// in order, each waiting while another processor is inside the host
    /// drivers.
    pub fn serve_wifi(&mut self, devices: &mut AppleDevices) {
        use stela_soc::bcm4387::host::{HostCommand, HostView};
        if !devices.wlan_present() {
            return;
        }
        self.wifi.native = true;
        let device = match self.radio() {
            Some(spare) => &self.spares[spare].link.device,
            None => &self.link.device,
        };
        let generation = device.scan_generation();
        if generation != self.wifi.generation {
            self.wifi.generation = generation;
            self.wifi.scan = device.scan_results();
        }
        let association = device.association();
        let join = self.wifi.join.take();
        let view_ms = output::millis_since(self.opened);
        let view = HostView {
            now_ms: view_ms,
            station: self.guest_mac.0,
            carrier: self.carrier == Some(true),
            association: association.as_ref(),
            scan_generation: generation,
            scan: &self.wifi.scan,
            join: join.as_ref(),
            guest_alive: self.up == Some(true),
            driver_crashes: super::DRIVER_CRASHES.load(core::sync::atomic::Ordering::Relaxed),
        };
        self.wifi.commands.extend(devices.wlan_serve(&view));
        let radio = self.radio();
        let link = match radio {
            Some(spare) => &mut self.spares[spare].link,
            None => &mut self.link,
        };
        while let Some(command) = self.wifi.commands.front() {
            let done = match command {
                HostCommand::Scan => link.request_scan_now().is_some(),
                HostCommand::Join { ssid, secret } => {
                    match link.join_network_now(ssid, secret.clone()) {
                        Some(taken) => {
                            output::arguments(format_args!(
                                "GUEST NETWORK macOS's Wi-Fi menu asked host adapter {} to join a \
                                 network: {}\n",
                                link.device.location(),
                                match (taken, radio) {
                                    (true, None) => "joining",
                                    (true, Some(_)) => "joining, the cable in use until it has",
                                    (false, _) => "refused",
                                }
                            ));
                            self.wifi.trying = taken.then_some(view_ms);
                            // An adapter that joins nothing, a wired one
                            // macOS moved to, says so at once.
                            if !taken {
                                self.wifi.join =
                                    Some(stela_drivers::net::Join::Failed { ssid: ssid.clone() });
                            }
                            true
                        }
                        None => false,
                    }
                }
            };
            if !done {
                break;
            }
            self.wifi.commands.pop_front();
        }
    }

    /// The spare that is macOS's Wi-Fi radio while a wired adapter carries
    /// macOS's network: the Wi-Fi chip that was its adapter, the only one
    /// among the spares ([`Self::open`] keeps wired ones). Not told by its
    /// address, which an Intel chip lacks while its firmware restarts.
    fn radio(&self) -> Option<usize> {
        if self.wireless() {
            return None;
        }
        self.spares
            .iter()
            .position(|spare| spare.link.device.wireless())
    }

    /// Serve macOS's Wi-Fi radio while a wired adapter carries its network
    /// ([`Self::radio`]), so macOS's Wi-Fi menu lists networks and joins one
    /// with a cable in too, where it listed none and refused every join. The
    /// radio only scans, the cable having its address, but for a join macOS
    /// asked for: once that is up, macOS's network moves to the radio, and
    /// the cable carries it until then.
    fn serve_radio(&mut self) {
        let Some(index) = self.radio() else {
            if self.wifi.held && self.link.hold_joins_now(false).is_some() {
                self.wifi.held = false;
            }
            return;
        };
        let now = output::millis_since(self.opened);
        let trying = self
            .wifi
            .trying
            .is_some_and(|since| now < since.saturating_add(RADIO_JOIN_MS));
        let link = &mut self.spares[index].link;
        if self.wifi.held == trying {
            if link.hold_joins_now(!trying).is_none() {
                return;
            }
            self.wifi.held = !trying;
        }
        let Some(up) = link.carrier_now() else {
            return;
        };
        for notice in link.notices_now().unwrap_or_default() {
            output::arguments(format_args!("HOST Wi-Fi NOTICE {notice}\n"));
        }
        if let Some(Some(join)) = link.join_now() {
            if let Some(record) = record(&join) {
                output::arguments(format_args!("{}", record.line()));
            }
            if !matches!(join, stela_drivers::net::Join::Joined { .. }) {
                self.wifi.trying = None;
            }
            self.wifi.join = Some(join);
        }
        if up && trying && self.wifi.trying.is_some() {
            self.take_spare(index, now, "macOS joined a Wi-Fi network there");
        }
    }

    /// The host adapter's carrier at its last look ([`Self::carrier`]).
    pub fn last_carrier(&self) -> Option<bool> {
        self.carrier
    }

    /// Whether previously dequeued outbound frames are still waiting to be
    /// handed to the host adapter.
    pub fn has_unsent(&self) -> bool {
        !self.unsent.is_empty()
    }

    /// The host adapter's carrier, looked at once per [`CARRIER_MILLIS`],
    /// for the guest adapter's link (`AppleDevices::network_carrier`):
    /// macOS sees a host link without carrier as an unplugged cable, and
    /// asks for an address again when it comes up. Each change is logged,
    /// so a log tells a host link that never came up from one whose frames
    /// went missing. While it has none, the spares are looked at too, and
    /// macOS moves to one whose link held ([`Self::move_to_spare`]). `None`
    /// between looks, or while another processor is inside the host
    /// drivers.
    pub fn carrier(&mut self) -> Option<bool> {
        if self.wifi.native {
            self.serve_radio();
        }
        if self.carrier.is_some() && output::millis_since(self.carrier_checked) < CARRIER_MILLIS {
            return None;
        }
        let carrier = self.link.carrier_now()?;
        self.carrier_checked = output::now();
        let now = output::millis_since(self.opened);
        let before = self.carrier.replace(carrier);
        if before != Some(carrier) {
            if carrier {
                self.up_since = Some(now);
                self.down_since = None;
                // A PC that started without an adapter has one now.
                if let Ok(mut absent) = ABSENT.0.try_borrow_mut() {
                    *absent = None;
                }
            } else {
                self.up_since = None;
                self.down_since.get_or_insert(now);
            }
            // What the adapter's own work took at most on the way to the
            // change: a Wi-Fi keeper's association, which held PE 0 for
            // 101 ms in boot 23, now waits across turns.
            let longest = self
                .longest_step
                .take()
                .map_or(String::from("-"), |(step, us)| {
                    format!("{}:{us}us", step.replace(' ', "_"))
                });
            output::arguments(format_args!(
                "GUEST NETWORK host adapter {} link {} keeper_longest={longest}\n",
                self.link.device.location(),
                if carrier { "up" } else { "down" }
            ));
            // An I219's rings and counters as its link went
            // (`Adapter::states_while_up`).
            if before == Some(true)
                && self.link.device.states_while_up()
                && let Some(Some(state)) = self.link.diagnostic_now()
            {
                output::arguments(format_args!(
                    "GUEST NETWORK host adapter {} at link down: {state}\n",
                    self.link.device.location()
                ));
            }
        }
        // The next boot's menu leaves its Wi-Fi page closed after a boot
        // whose wired network was up (`wifi_prompt`): once its link held,
        // so a port that blinks up for a moment does not close it.
        if carrier
            && !self.wired_recorded
            && !self.link.device.wireless()
            && network_link::steady(self.up_since, now, network_link::WIRED_STEADY_MS)
        {
            self.wired_recorded = true;
            let line = stela_boot_core::wifi_prompt::Record::Wired.line();
            output::arguments(format_args!("{line}"));
        }
        // The Wi-Fi keeper's notices: each stage and failure, once.
        for notice in self.link.notices_now().unwrap_or_default() {
            output::arguments(format_args!("HOST Wi-Fi NOTICE {notice}\n"));
        }
        // What a Wi-Fi join came to, for the next boot's menu.
        if let Some(Some(join)) = self.link.join_now() {
            if let Some(record) = record(&join) {
                output::arguments(format_args!("{}", record.line()));
            }
            // The guest's native Wi-Fi chip hears it too.
            self.wifi.join = Some(join);
        }
        if !carrier && self.move_to_spare(now) {
            // The new adapter's carrier is looked at, and logged, next.
            return Some(false);
        }
        Some(carrier)
    }

    /// While the host adapter has no carrier, each spare's, and macOS moved
    /// to the first whose link held once the adapter's has been down long
    /// enough (`network_link::guest_switch`): the spare takes the guest's
    /// station address and the adapter becomes a spare. With no link on any,
    /// macOS's native Wi-Fi gets its radio back (`network_link::wifi_home`),
    /// whose address the guest has had all along. Whether it moved.
    fn move_to_spare(&mut self, now: u64) -> bool {
        // A phone unplugged, or whose tethering was turned off and on, is
        // another device the next time: the one that left is let go.
        let mut at = 0;
        while at < self.spares.len() {
            match self.spares[at].link.gone_now() {
                None => return false,
                Some(false) => at += 1,
                Some(true) => {
                    let spare = self.spares.remove(at);
                    output::arguments(format_args!(
                        "GUEST NETWORK spare adapter {} left\n",
                        spare.link.device.location()
                    ));
                }
            }
        }
        for spare in self.spares.iter_mut().filter(|spare| !spare.refused) {
            let Some(up) = spare.link.carrier_now() else {
                return false;
            };
            spare.up_since = match up {
                true => spare.up_since.or(Some(now)),
                false => None,
            };
        }
        let since: Vec<Option<u64>> = self
            .spares
            .iter()
            .map(|spare| spare.up_since.filter(|_| !spare.refused))
            .collect();
        let switch = network_link::guest_switch(now, self.down_since, &since);
        let home = || {
            let wireless: Vec<bool> = self
                .spares
                .iter()
                .map(|spare| {
                    spare.link.device.wireless() && spare.link.device.mac() == self.guest_mac
                })
                .collect();
            let here = !self.wifi.native || self.wireless();
            network_link::wifi_home(now, self.down_since, here, &wireless)
        };
        let Some(index) = switch.or_else(home) else {
            return false;
        };
        let spare = &mut self.spares[index];
        // A chip whose own address the guest has needs none written.
        let adopted = match spare.link.device.mac() == self.guest_mac {
            true => Some(true),
            false => spare.link.adopt_now(self.guest_mac),
        };
        match adopted {
            Some(true) => {}
            Some(false) => {
                spare.refused = true;
                spare.up_since = None;
                output::arguments(format_args!(
                    "GUEST NETWORK spare adapter {} refused the guest's station address; macOS stays\n",
                    spare.link.device.location()
                ));
                return false;
            }
            None => return false,
        }
        let held = since[index].map_or(0, |up| now.saturating_sub(up));
        let down = self.down_since.map_or(0, |down| now.saturating_sub(down));
        let why = format!("no link there for {down} ms, a link here for {held} ms");
        self.take_spare(index, now, &why);
        true
    }

    /// Spare `index` becomes macOS's host adapter, and that a spare.
    fn take_spare(&mut self, index: usize, now: u64, why: &str) {
        let spare = self.spares.remove(index);
        let old = core::mem::replace(&mut self.link, spare.link);
        output::arguments(format_args!(
            "GUEST NETWORK moved to host adapter {} from {}: {why}\n",
            self.link.device.location(),
            old.device.location()
        ));
        super::ident::set(
            super::ident::Kind::Network,
            format_args!("{}", self.link.device.location()),
        );
        self.spares.push(Spare {
            link: old,
            up_since: None,
            refused: false,
        });
        // The new adapter's carrier is looked at at once, its change logged
        // and its receive signal pointed as the first link's was.
        self.carrier = None;
        self.down_since = Some(now);
        self.up_since = None;
        self.wired_recorded = false;
        self.longest_step = None;
        self.retargeted = false;
    }

    /// Whether this guest network adapter shares the global host drivers'
    /// lock (USB adapters over xHCI) rather than owning an independent PCIe
    /// controller domain.
    pub fn uses_shared_lock(&self) -> bool {
        self.link.domain == Domain::Shared
    }

    /// Report the guest's link state as `status` gives it.
    pub fn status(&mut self, status: Option<(bool, stela_soc::machine::UsbNetworkCounters)>) {
        let up = status.is_some_and(|(up, _)| up);
        if let Some((_, counters)) = status {
            self.counters = counters;
        }
        if up && !self.retargeted {
            self.retargeted = true;
            let apic = RECEIVE_CORE.load(core::sync::atomic::Ordering::Relaxed);
            if let Some(message) = super::host::network_signal(apic) {
                // Only an adapter that signals is asked to move its signal;
                // a polled one says so rather than naming a missing entry.
                let signals = self.link.signals();
                let link = &mut self.link;
                let signal = network_link::receive_signal(signals, || link.retarget(message));
                let line = network_link::receive_signal_line(
                    signal,
                    self.link.device.location(),
                    apic,
                    super::interrupts::NETWORK_VECTOR,
                );
                output::arguments(format_args!("{line}"));
            }
        }
        if self.up != Some(up) {
            self.up = Some(up);
            let counters = status.map(|(_, counters)| counters).unwrap_or_default();
            output::arguments(format_args!(
                "GUEST NETWORK link {} {counters:?}\n",
                if up { "up" } else { "down" }
            ));
        }
    }

    /// The beat report's line: the frames the guest adapter moved each way
    /// and dropped (oversized, filtered and overflowed), and the NCM blocks
    /// from the guest that did not decode, so a run shows whether traffic
    /// moves. While the host adapter has no link, or the guest has sent
    /// frames and the host adapter has given it none, not even a dropped
    /// one, the adapter's own state line follows once a minute: a log that
    /// kept no early lines still shows whether its link, PHY, receive ring
    /// and interrupts work.
    pub fn report(&mut self) {
        // Once a minute, when they changed: whether the guest's lookups of
        // Apple's services were answered, its HTTPS connections to them
        // accepted or reset, TLS stopped with an alert, and its clock
        // against a time server's. Counts and codes only, no name or
        // address.
        if self.facts_reports.is_multiple_of(SILENT_REPORTS) {
            if let Some(line) = self.facts.line() {
                output::arguments(format_args!("GUEST NETWORK facts {line}\n"));
            }
            // The guest's frames by kind and what its lease gave it: a
            // guest that asks for no name is told as one without an
            // address, without a router or without a name server.
            if let Some(line) = self.kinds.line() {
                output::arguments(format_args!("GUEST NETWORK kinds {line}\n"));
            }
            // How fast they went, and whose time they took.
            if let Some(line) = self.pace.line() {
                output::arguments(format_args!("GUEST NETWORK pace {line}\n"));
            }
        }
        self.facts_reports = self.facts_reports.wrapping_add(1);
        // A guest DHCP client that went unanswered: what it sent and what
        // the host adapter received meanwhile, so a guest-side failure is
        // told from a host-side one.
        if let Some(line) = self
            .dhcp
            .overdue(output::millis_since(self.opened), self.carrier)
        {
            output::arguments(format_args!("GUEST NETWORK dhcp {line}\n"));
            // The host adapter's own registers and rings then: a receive
            // ring the chip and driver disagree on, a fetch mode left or
            // frames that missed their buffers show here, where boot 1 of
            // 0.6.0 had frames flowing and so never logged them.
            if let Some(Some(state)) = self.link.diagnostic_now() {
                output::arguments(format_args!(
                    "GUEST NETWORK host adapter while dhcp went unanswered: {state}\n"
                ));
            }
        }
        let counters = self.counters;
        output::arguments(format_args!(
            "GUEST NETWORK frames link={} host_link={} to_host={} to_guest={} drops={} \
             oversized={} filtered={} overflowed={} malformed={}\n",
            match self.up {
                Some(true) => "up",
                Some(false) => "down",
                None => "unknown",
            },
            match self.carrier {
                Some(true) => "up",
                Some(false) => "down",
                None => "unknown",
            },
            counters.to_host,
            counters.to_guest,
            counters.oversized + counters.filtered + counters.overflowed,
            counters.oversized,
            counters.filtered,
            counters.overflowed,
            counters.malformed
        ));
        // Frames the host adapter gave, delivered or dropped at the guest's
        // filter or full queue (`oversized` counts both ways).
        let given = counters.to_guest + counters.filtered + counters.overflowed;
        let what = if self.carrier == Some(false) {
            "has no link"
        } else if counters.to_host != 0 && given == 0 {
            "gave the guest no frame"
        } else {
            self.silent_reports = 0;
            self.report_state_while_up();
            return;
        };
        if self.silent_reports.is_multiple_of(SILENT_REPORTS)
            && let Some(Some(state)) = self.link.diagnostic_now()
        {
            output::arguments(format_args!("GUEST NETWORK host adapter {what}: {state}\n"));
        }
        self.silent_reports = self.silent_reports.wrapping_add(1);
    }

    /// While the guest's traffic flows, the state line of an adapter that
    /// gives it then (`Adapter::states_while_up`, an I219) once a minute:
    /// its rings' heads and tails, the sent frames written back with a
    /// collision or underrun flag, and the MAC's counts since the last line,
    /// so a slow, lossy link tells frames that failed on send from frames
    /// the network lost.
    fn report_state_while_up(&mut self) {
        if !self.link.device.states_while_up() {
            return;
        }
        let due = self.state_reports.is_multiple_of(SILENT_REPORTS);
        self.state_reports = self.state_reports.wrapping_add(1);
        if due && let Some(Some(state)) = self.link.diagnostic_now() {
            output::arguments(format_args!(
                "GUEST NETWORK host adapter {} state: {state}\n",
                self.link.device.location()
            ));
        }
    }

    /// Read frames from the host adapter while the guest's receive queue
    /// had `room` and nothing read earlier still waits, without the devices'
    /// lock: the adapter's MMIO and DMA can wait milliseconds on the host.
    /// While another processor is inside the host drivers the frames wait
    /// in the adapter's ring for the next turn: a turn does not wait for
    /// the drivers' lock, which can be held for longer than a PE's exit
    /// may take. Each frame is read only while `more` allows it (the
    /// part's own time, `service_watch::Budget`): a Wi-Fi adapter's read
    /// also polls its connection keeper, so a burst of reads is cut short
    /// and the rest waits in the ring. The frames read.
    pub fn receive(&mut self, room: bool, more: &mut dyn FnMut() -> bool) -> usize {
        if !room || !self.received.is_empty() {
            return 0;
        }
        while self.received.len() < RECEIVE_BURST && more() {
            let Some(received) = self.link.receive_now() else {
                break;
            };
            match received {
                Ok(Some(frame)) => {
                    self.facts.inbound(&frame);
                    self.kinds.inbound(&frame, self.guest_mac.0);
                    self.pace.inbound(&frame, output::millis_since(self.opened));
                    self.dhcp.inbound(&frame);
                    self.received.push_back(frame);
                }
                Ok(None) => break,
                Err(error) => {
                    self.refuse(error.into());
                    break;
                }
            }
        }
        self.received.len()
    }

    /// Give the guest the frames read so far while its receive queue has
    /// room. The guest's queues are the only bound: the rest wait here and
    /// then in the host adapter's ring, which drops on overflow as the
    /// hardware does.
    pub fn deliver(&mut self, devices: &mut AppleDevices) {
        while !self.received.is_empty() && devices.network_room() {
            if let Some(frame) = self.received.pop_front() {
                // Without an attached adapter the frame has nowhere to go.
                let _ = devices.network_deliver_owned(frame);
            }
        }
    }

    /// The frames the guest queued, taken from its devices, for
    /// [`Self::transmit`] to send without them. None while frames a full
    /// host ring refused still wait: the guest's queue holds the rest.
    pub fn queued(&self, devices: &mut AppleDevices) -> Vec<Vec<u8>> {
        if !self.unsent.is_empty() {
            return Vec::new();
        }
        core::iter::from_fn(|| devices.network_take()).collect()
    }

    /// Send in queue order and return the last sent frame's reusable
    /// storage. A full host ring keeps that frame and the ones after it for
    /// the next turn, as Linux requeues a `NETDEV_TX_BUSY` frame, and so
    /// does another processor inside the host drivers, whose lock a turn
    /// does not wait for. A frame sent while the host link has no carrier
    /// is dropped, as a NIC without a cable drops it: the guest sees the
    /// link down ([`Self::carrier`]), and that is no refusal. Each frame is
    /// sent only while `more` allows it (the part's own time): the rest
    /// wait as a full ring's do.
    pub fn transmit(
        &mut self,
        frames: Vec<Vec<u8>>,
        more: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<u8>> {
        let now = output::millis_since(self.opened);
        for frame in &frames {
            self.facts.outbound(frame);
            self.kinds.outbound(frame);
            self.pace.outbound(frame, now);
            self.dhcp.outbound(frame, now);
        }
        self.unsent.extend(frames);
        let mut reusable = None;
        while let Some(frame) = self.unsent.front() {
            if !more() {
                break;
            }
            match self.link.transmit_now(frame) {
                Some(Ok(())) => {}
                None | Some(Err(LinkError::Busy)) => break,
                Some(Err(LinkError::NoCarrier)) => {}
                Some(Err(error)) => self.refuse(error.into()),
            }
            reusable = self.unsent.pop_front();
        }
        reusable
    }

    /// The host adapter's slowest step of its own since the last call
    /// (`Link::slowest_step`): a Wi-Fi adapter's connection keeper names
    /// its scan, join, configuration or keys. Memory only, no register. The
    /// longest since the last carrier change goes on that change's line
    /// ([`Self::carrier`]).
    pub fn slowest_step(&mut self) -> Option<(&'static str, u64)> {
        let slowest = self.link.device.slowest_step();
        if let Some((_, us)) = slowest
            && self.longest_step.is_none_or(|(_, longest)| us > longest)
        {
            self.longest_step = slowest;
        }
        slowest
    }

    fn refuse(&mut self, error: NetError) {
        if !core::mem::replace(&mut self.refused, true) {
            output::arguments(format_args!("GUEST NETWORK refused: {error}\n"));
        }
    }
}
