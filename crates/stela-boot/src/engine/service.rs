//! The host's service between guest slices: the restore host, the host's
//! inputs, network and NOR, its power button and the log stores. The guest
//! storage's host transfers need none: its controller submits each one and
//! completes it once the disk has (`ans::host`).
//!
//! Guest time passes while a PE's core serves the host, and another PE may
//! spin on a lock the served PE's guest holds; XNU panics when a spinlock
//! is held past its timeout. With every PE on a host core of its own, a PE
//! that waits for an interrupt serves the host ([`serve`]), as it holds no
//! such lock, and a device that leaves bytes for the host wakes one that
//! sleeps (`Hub::request_service`). The boot PE serves whole only while it
//! waits for an interrupt itself, or always when the PEs run serialized.
//! Once no PE has served for [`STARVED_MILLIS`] it takes one bounded step
//! between its slices ([`step`]): the parts in turn, until one ends past
//! [`STEP_MICROS`], the next step going on from the part after it. The
//! shared count stops at what its guest code earned while it serves
//! (`clock`), so a step stops every PE's time for its length.
//!
//! A PE that serves answers no interrupt and runs no timer of its own, and
//! another core's XNU times its answers. So every turn runs inside
//! `Machine::serve_host`, which keeps its PE reachable: a wake that brings
//! it an interrupt kicks its core and marks the shared count, as its own
//! timer's deadline does, and the count holds a stall limit past that if
//! the PE stays out. The turn looks for such guest work before each part
//! after its first (`GuestWatch`, `service_watch::Turn`) and leaves the
//! rest to a later turn, so the guest waits at most for the part that
//! runs. Guest work is an interrupt the PE takes or that ends its wait, or
//! its own timer that can fire, counted from no earlier than the moment it
//! began to serve. A part whose own time kept that work waiting past
//! [`LATE_MILLIS`] is named in the `HOST SERVICE SLOW` line with what
//! waited; a wait that began before the part is the turn's, in one
//! `HOST SERVICE LATE` line.
use super::{
    audio, bluetooth, host, input, install_progress, network, nor, output, parallel, power,
    restore, usb,
};
use alloc::{format, string::String};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use stela_boot_core::{
    host_core::Taker,
    service_watch::{Budget, Late, LongSteps, SlowParts, Split, Turn, blame},
    shutdown::{Mode as Shutdown, Requests as ShutdownRequests},
};
use stela_engine::machine::engine::{GuestWatch, Pending};

static SHUTDOWN: ShutdownRequests = ShutdownRequests::new();

/// Queue a native driver's power request without reentering host services
/// from a Linux callback. Installation of the service does not clear it.
pub(super) fn request_shutdown(force: bool) {
    SHUTDOWN.request(if force {
        Shutdown::Forced
    } else {
        Shutdown::Orderly
    });
}

/// Stop the guest and restart the PC: what NVRAM records at the stop
/// chooses the next boot: the Metal plugin repair's.
pub(super) fn request_restart() {
    SHUTDOWN.request(Shutdown::Restart);
}

pub(super) fn shutdown_pending() -> bool {
    SHUTDOWN.pending()
}

/// How long the host may go unserved before the boot PE serves it: a PE's
/// wait returns to its run loop at least this often
/// (`WAIT_POLLS_PER_SECOND`), so with any PE idle it is served first. A
/// device's request with no PE asleep to take it (bytes for the host while
/// every PE runs) waits [`REQUESTED_MILLIS`] at most.
const STARVED_MILLIS: u64 = 50;
const REQUESTED_MILLIS: u64 = 2;

/// How long a step a PE that runs guest code takes ([`step`]) may go on:
/// about what a slice that ran no blocks takes from its guest code. A part
/// that takes longer still ends.
const STEP_MICROS: u64 = 1000;

/// How long a part made of pieces it can stop between (the network's
/// frames each way) starts new ones in one turn (`service_watch::Budget`):
/// the rest waits for the next turn, which follows at the next slice. One
/// piece that runs longer still ends; the Wi-Fi association's 101 ms wait
/// is no longer one (`rtw89 ax::live::Live::begin_association`).
const PIECE_MICROS: u64 = 2000;

/// The Wi-Fi keeper steps of [`PIECE_MICROS`] or more inside a service
/// turn, each a `HOST SERVICE KEEPER` line: the first few of a boot, then
/// only one twice the longest so far.
static KEEPER_STEPS: LongSteps = LongSteps::new();

/// The network part's pieces, as its slow line names them.
const NETWORK_PIECES: [&str; 5] = ["carrier", "queued", "transmit", "receive", "deliver"];

/// Seconds between the service's own reports.
const REPORT_SECONDS: u64 = 10;

/// Seconds between stores of the PMU upcount's anchor (`nor::HostNor`),
/// after the first, which goes once the guest's time has started, and
/// before the one at the stop. One 4 KiB write each. The next boot's
/// upcount is the anchor's plus the wall time since it, so with a host wall
/// time a lost last store costs nothing; without one the upcount goes on
/// from the last stored anchor and loses at most this interval.
const ANCHOR_SECONDS: u64 = 600;

/// The longest a part that calls the host drivers (the logs, network,
/// Bluetooth and NOR) is left to a later turn because another core holds
/// the drivers' lock: a turn does not wait for the GPUs' pump, which can
/// hold it for milliseconds, while that part ran recently.
const DEFERRED_MILLIS: u64 = 20;

/// Minimum interval between idle network polls on the host core when the
/// previous turn saw no TX or RX frames and no partial burst: keeps Wi-Fi
/// adapters from waking PCIe ASPM L1 on every 500 us turn and contending on
/// the host drivers' lock while keeping full cadence during active traffic.
const NETWORK_IDLE_MILLIS: u64 = 3;

/// The parts a turn runs, in order: the inputs first, as a pointer's motion
/// is what the guest's user waits on.
const INPUTS: usize = 0;
const LOGS: usize = 1;
const NETWORK: usize = 2;
const HOST_NETWORK: usize = 3;
const BLUETOOTH: usize = 4;
const NOR: usize = 5;
const RESTORE: usize = 6;
const TURN_PARTS: usize = 7;

/// The host interfaces the service owns for the whole run.
pub(super) struct Service {
    devices: parallel::Board,
    restore: Option<restore::Experiment>,
    input: Option<input::HostInput>,
    usb: Option<usb::HostUsb>,
    bluetooth: Option<bluetooth::HostBluetooth>,
    audio: Option<audio::GuestAudio>,
    network: Option<network::GuestNetwork>,
    nor: Option<nor::HostNor>,
    power: power::HostPowerControl,
    tsc_hz: u64,
    log_flushed: u64,
    reported: u64,
    /// When the RTC anchor was last stored, `None` before the first.
    anchored: Option<u64>,
    /// The part the next service starts at: after the last one a step
    /// ended on, else the first.
    next: usize,
    /// When each part last ran, for [`DEFERRED_MILLIS`].
    ran: [u64; TURN_PARTS],
    /// Whether the last network turn moved no frames and left no cut burst.
    network_idle: bool,
    #[cfg(feature = "diagnostics")]
    input_peak: Option<InputTurn>,
}

/// The host's keyboards and pointers, the USB controllers new ones arrive
/// on, and the Bluetooth controller behind the guest's.
pub(super) struct Peripherals {
    pub input: Option<input::HostInput>,
    pub usb: Option<usb::HostUsb>,
    pub bluetooth: Option<bluetooth::HostBluetooth>,
    /// The guest's USB speaker (`--audio`).
    pub audio: Option<audio::GuestAudio>,
}

impl Service {
    pub(super) fn new(
        devices: parallel::Board,
        restore: Option<restore::Experiment>,
        Peripherals {
            input,
            usb,
            bluetooth,
            audio,
        }: Peripherals,
        network: Option<network::GuestNetwork>,
        nor: Option<nor::HostNor>,
        power: power::HostPowerControl,
        tsc_hz: u64,
    ) -> Self {
        // The service moves between cores: its stamps across turns are
        // the corrected count, not one core's raw TSC.
        let now = host::fresh_counter();
        Self {
            devices,
            restore,
            input,
            usb,
            bluetooth,
            audio,
            network,
            nor,
            power,
            tsc_hz,
            log_flushed: now,
            reported: now,
            anchored: None,
            next: 0,
            ran: [now; TURN_PARTS],
            network_idle: false,
            #[cfg(feature = "diagnostics")]
            input_peak: None,
        }
    }

    pub(super) fn power(&self) -> &power::HostPowerControl {
        &self.power
    }

    /// Store what the guest committed since the last service, the caller
    /// waiting: at the stop, before the PC restarts or turns off.
    pub(super) fn stop(&mut self, before: &str) {
        if let Some(nor) = self.nor.as_mut() {
            let repair = super::bundle_repair::change_pending();
            let (mut dirty, anchor, image) = self.devices.with(|devices| {
                (
                    nor::HostNor::dirty(devices),
                    devices.rtc_anchor(),
                    repair.then(|| devices.nor_image()).flatten(),
                )
            });
            // The automatic plugin repair's record, on top of what the
            // guest committed: the guest no longer writes its NOR.
            if let Some(mut image) = image {
                dirty.extend(super::bundle_repair::at_stop(&mut image));
            }
            nor.store(dirty);
            if let Some(anchor) = anchor {
                nor.keep_anchor(anchor);
            }
            let durable = nor.finish();
            super::bundle_repair::stored(&durable);
        }
        #[cfg(feature = "nvk")]
        super::gpu::gate::stop(|| self.devices.serve(|devices| devices.stop_gpu_gates()));
        // A host Bluetooth controller lent to the guest is shut down as
        // Linux closes one, so the next system finds it (its drop).
        drop(self.bluetooth.take());
        // A MediaTek Wi-Fi, started or not, is handed back as Linux's
        // shutdown hands it back, not left with this boot's firmware
        // running.
        super::storage::hand_back_wifi(before);
    }

    /// One service: its quick parts first, the restore's copy of what it
    /// read ahead to the guest among them, then the restore's read ahead,
    /// verification and answers and another copy, which a waiting PE leaves
    /// to a later service once an interrupt comes for it (`boot` serves them
    /// whole); whether it ran the parts to the last.
    fn serve(&mut self, boot: bool, step: bool, watch: &GuestWatch) -> bool {
        if let Some(mode) = SHUTDOWN.take(boot) {
            output::arguments(format_args!("POWER native shutdown: {mode:?}\n"));
            match mode {
                Shutdown::Forced => {
                    super::update::guest_stopped();
                    self.stop("power-off");
                    self.power.power_off();
                }
                Shutdown::Restart => {
                    super::update::guest_stopped();
                    self.stop("restart");
                    self.power.restart();
                }
                Shutdown::Orderly => self
                    .devices
                    .serve(|devices| self.power.request_shutdown(devices)),
            }
        }
        let Self {
            devices,
            restore,
            input,
            usb,
            bluetooth,
            audio,
            network,
            nor,
            power,
            tsc_hz,
            log_flushed,
            reported,
            anchored,
            next,
            ran,
            network_idle,
            #[cfg(feature = "diagnostics")]
            input_peak,
        } = self;
        let mut lap = Lap::new(*tsc_hz, boot, step, watch);
        let now = host::rdtsc();
        // What another turn, maybe on another core, compares: the corrected
        // count, at `COUNTER_HZ`, as the raw TSCs of cores whose counters
        // agree only through a software offset differ by seconds.
        let stamp = host::fresh_counter();
        let millis = host::COUNTER_HZ / 1000;
        // The guest console's input, which its device model takes under
        // the devices' lock and so cannot wait for the host's port there.
        super::feed_console_input();
        let fed = host::rdtsc();
        // A service runs the parts from where the last one stopped on: a
        // step until one ends past its time; any turn, once a part ran,
        // until guest work comes for its PE (an interrupt for it or its own
        // timer), and a waiting PE's until an interrupt comes for its core,
        // as whoever sent it times the answer and the count holds for it
        // only a stall limit (`clock`, `GuestWatch`).
        let from = core::mem::take(next);
        let limit = *tsc_hz / 1_000_000 * STEP_MICROS;
        let deferred = millis * DEFERRED_MILLIS;
        let mut turn = Turn::new(from, now, step.then_some(limit));
        let guest = || watch.pending(host::fresh_counter()).is_some();
        let network_idle_window = stamp.wrapping_sub(ran[NETWORK]) < NETWORK_IDLE_MILLIS * millis;
        // Whether `part` runs in this turn; `drivers` when it calls the host
        // drivers, whose lock another core may hold: such a part is left
        // to a later turn without ending this one.
        let mut due = |part: usize, drivers: bool, turn: &mut Turn| {
            if drivers
                && super::storage::host_drivers_taken()
                && stamp.wrapping_sub(ran[part]) < deferred
            {
                return false;
            }
            if !turn.due(part, host::rdtsc(), !boot && host::interrupted(), guest()) {
                return false;
            }
            ran[part] = stamp;
            true
        };
        #[cfg(feature = "diagnostics")]
        let mut input_turn = InputTurn {
            start: lap.started,
            boot,
            ..InputTurn::default()
        };
        // The network part stopped at its budget with frames left.
        let mut network_cut = false;
        let inputs_due = due(INPUTS, false, &mut turn);
        if let Some(usb) = usb.as_mut().filter(|_| inputs_due) {
            let arrived = usb.poll();
            if let Some(input) = input.as_mut() {
                input.add(arrived);
            }
            let links = usb.take_links();
            if !links.is_empty() {
                network::arrived(network.as_mut(), links, usb.root());
            }
            // The part's time holds the console's input before it: the
            // host's port is read outside every lock.
            let console = fed.wrapping_sub(now);
            let (hz, split) = (*tsc_hz, usb.split());
            lap.part_of(Part::Usb, |took| {
                format!(
                    " console={}{}",
                    u128::from(console) * 1_000_000 / u128::from(hz.max(1)),
                    split.line(took.saturating_sub(console), hz),
                )
            });
        }
        if let Some(input) = input.as_mut().filter(|_| inputs_due) {
            #[cfg(feature = "diagnostics")]
            {
                input_turn.usb_done = host::rdtsc();
            }
            let mut inputs = input.read(
                step,
                #[cfg(feature = "diagnostics")]
                &mut input_turn,
            );
            #[cfg(feature = "diagnostics")]
            {
                input_turn.read_done = host::rdtsc();
                input_turn.reports = inputs.len();
            }
            input.host_cursor(&mut inputs, host::rdtsc(), *tsc_hz);
            super::cursor::inputs(&inputs, host::rdtsc());
            if !inputs.is_empty() {
                devices.serve(|devices| {
                    #[cfg(feature = "diagnostics")]
                    {
                        input_turn.delivery_entered = host::rdtsc();
                    }
                    input.deliver_all(devices, inputs);
                });
            } else if input.leds_due() {
                devices.serve(|devices| input.note_leds(devices));
            }
            lap.part(Part::Input);
            #[cfg(feature = "diagnostics")]
            {
                input_turn.end = lap.started;
                if input_peak
                    .as_ref()
                    .is_none_or(|prior| input_turn.duration() > prior.duration())
                {
                    *input_peak = Some(input_turn);
                }
            }
        }
        if due(LOGS, true, &mut turn) {
            // The logs' disks are looked at without waiting for the host
            // drivers: a store another processor's driver call holds up
            // goes on at a later turn.
            let ((), drivers) = super::storage::without_waiting(*tsc_hz, || {
                if stamp.wrapping_sub(*log_flushed) >= host::COUNTER_HZ {
                    output::flush_due();
                    *log_flushed = host::fresh_counter();
                } else {
                    output::advance_logs();
                }
            });
            lap.part_of(Part::Log, |_| drivers);
        }
        let network_due = network.as_ref().is_some_and(|net| {
            let idle_skip = !boot
                && super::host_core::here()
                && net.wireless()
                && *network_idle
                && !net.has_unsent()
                && network_idle_window
                && !devices
                    .try_with(|devices| devices.network_has_outbound())
                    .unwrap_or(true);
            !idle_skip && due(NETWORK, true, &mut turn)
        });
        if let Some(network) = network.as_mut().filter(|_| network_due) {
            // The host adapter's sends and receives wait outside the
            // devices' lock, which every PE's device accesses take.
            let mut split = Split::new(NETWORK_PIECES);
            let started = host::rdtsc();
            let carrier = network.carrier();
            let queued = host::rdtsc();
            split.add(0, started, queued);
            let (frames, status, room) = devices.with(|devices| {
                let frames = network.queued(devices);
                (frames, devices.network_status(), devices.network_room())
            });
            network.status(status);
            let sending = host::rdtsc();
            split.add(1, queued, sending);
            // The part's own time (`PIECE_MICROS`): frames past it wait in
            // the guest's queue and the adapter's ring for the next turn.
            let mut budget = Budget::new(started, *tsc_hz / 1_000_000 * PIECE_MICROS);
            let (to_send, mut sent) = (frames.len(), 0usize);
            let reusable = network.transmit(frames, &mut || {
                let more = budget.allows(host::rdtsc());
                sent += usize::from(more);
                more
            });
            let receiving = host::rdtsc();
            split.add(2, sending, receiving);
            let read = network.receive(room, &mut || budget.allows(host::rdtsc()));
            let delivering = host::rdtsc();
            split.add(3, receiving, delivering);
            network_cut = budget.cut();
            *network_idle = to_send == 0 && read == 0 && !network_cut;
            // Served, as a received frame is: a carrier change is a
            // notification the guest's controller must pick up.
            devices.serve(|devices| {
                if let Some(carrier) = carrier {
                    devices.network_carrier(carrier);
                }
                if let Some(frame) = reusable {
                    devices.network_recycle(frame);
                }
                // The guest's native Wi-Fi function, when it has one,
                // scans and joins through the host adapter.
                network.serve_wifi(devices);
                // A join or a leave moves the guest's network between the
                // two: the adapter's cable follows in the same turn.
                if let Some(carrier) = network.last_carrier() {
                    devices.network_carrier(carrier);
                }
                network.deliver(devices);
            });
            split.add(4, delivering, host::rdtsc());
            // The Wi-Fi keeper's slowest step inside the adapter's calls:
            // a slow part names it (`HOST SERVICE SLOW ... keeper=`).
            let slowest = network.slowest_step();
            if let Some((step, us)) = slowest
                && KEEPER_STEPS.worth(us, PIECE_MICROS)
            {
                output::arguments(format_args!(
                    "HOST SERVICE KEEPER keeper={} us={us} boot={boot} step={} pe={}\n",
                    step.replace(' ', "_"),
                    lap.step,
                    watch.pe(),
                ));
            }
            let (hz, cut) = (*tsc_hz, network_cut);
            lap.part_of(Part::Network, |took| {
                let keeper = slowest.map_or(String::from("-"), |(step, us)| {
                    format!("{}:{us}", step.replace(' ', "_"))
                });
                format!(
                    "{} sent={sent}/{to_send} read={read} cut={cut} keeper={keeper}",
                    split.line(took, hz)
                )
            });
        }
        let mut bluetooth_cut = false;
        // An install's own network, which its restore uses minutes apart.
        if let Some(experiment) = restore
            .as_mut()
            .filter(|experiment| experiment.network_due() && due(HOST_NETWORK, true, &mut turn))
        {
            let slowest = experiment.keep_network(network.as_mut());
            lap.part_of(Part::Network, |_| {
                let keeper = slowest.map_or(String::from("-"), |(step, us)| {
                    format!("{}:{us}", step.replace(' ', "_"))
                });
                format!(" install_network keeper={keeper}")
            });
        }
        if let Some(bluetooth) = bluetooth
            .as_mut()
            .filter(|_| due(BLUETOOTH, true, &mut turn))
        {
            let (packets, room, status) = devices.with(|devices| bluetooth.queued(devices));
            bluetooth.status(status);
            // The part's own time (`PIECE_MICROS`), as the network's: the
            // controller's wait for one packet can take half a second, which
            // kept the boot PE's guest from its slice for as long, against
            // XNU's half-second watchdog. The rest waits in the link for a
            // later turn. `allows` compares raw TSCs, so the start is one
            // taken now (`stamp` counts at `COUNTER_HZ`, not at `tsc_hz`).
            let started = host::rdtsc();
            let mut budget = Budget::new(started, *tsc_hz / 1_000_000 * PIECE_MICROS);
            bluetooth.transmit(packets, &mut || budget.allows(host::rdtsc()));
            let received = bluetooth.receive(room, &mut || budget.allows(host::rdtsc()));
            bluetooth_cut = budget.cut();
            if !received.is_empty() || bluetooth.failure_due() {
                devices.serve(|devices| bluetooth.deliver(devices, received));
            }
            lap.part(Part::Bluetooth);
        }
        // The guest's speaker calls no host driver: it runs each turn, at
        // most every few milliseconds, outside the parts' order.
        if let Some(audio) = audio.as_mut() {
            audio.serve(devices, stamp);
        }
        if due(NOR, true, &mut turn) {
            let mut drivers = String::new();
            if let Some(nor) = nor {
                let due = anchored
                    .is_none_or(|at| stamp.wrapping_sub(at) >= ANCHOR_SECONDS * host::COUNTER_HZ);
                let (dirty, anchor) = devices.with(|devices| {
                    let anchor = due.then(|| devices.rtc_anchor()).flatten();
                    (nor::HostNor::dirty(devices), anchor)
                });
                if anchor.is_some() {
                    *anchored = Some(stamp);
                }
                // As the logs' stores: never waiting for the host drivers.
                let ((), line) = super::storage::without_waiting(*tsc_hz, || {
                    nor.store(dirty);
                    if let Some(anchor) = anchor {
                        nor.keep_anchor(anchor);
                    }
                });
                drivers = line;
            }
            if let Some(pressed) = power.pressed() {
                devices.serve(|devices| power.press(devices, pressed));
            }
            if let Some(request) = super::lid::take_request() {
                devices.serve(|devices| lid_request(devices, request));
            }
            super::battery::serve(devices);
            lap.part_of(Part::Nor, |_| drivers);
        }
        if let Some(experiment) = restore.as_mut().filter(|_| due(RESTORE, false, &mut turn)) {
            // What was read ahead goes to the guest first: a service is
            // usually due because the guest's window opened, and the read
            // ahead can take milliseconds. The source is then read, and the
            // guest's requests answered, outside the devices' lock, which
            // every PE's device accesses take, and the answers and new
            // chunks copied in turn.
            experiment.pump();
            devices.serve(|devices| experiment.poll(devices));
            lap.part(Part::Restore);
            // The read ahead and its work wait for a later turn once guest
            // work came for this PE, or, on a waiting PE, an interrupt.
            if turn.goes_on(host::rdtsc(), !boot && host::interrupted(), guest()) {
                experiment.prefetch();
                let prefetched = host::rdtsc();
                experiment.work();
                let (hz, work) = (*tsc_hz, host::rdtsc().wrapping_sub(prefetched));
                lap.part_of(Part::Read, |took| {
                    let us = |ticks: u64| u128::from(ticks) * 1_000_000 / u128::from(hz.max(1));
                    format!(
                        " prefetch_us={} work_us={}",
                        us(took.saturating_sub(work)),
                        us(work)
                    )
                });
                devices.serve(|devices| experiment.poll(devices));
                lap.part(Part::Restore);
            }
            // How much of the system image has gone, for the install's
            // progress, which the boot PE reports: all of it once its job
            // is gone, as this turn's polls may have sent its last chunk
            // and then ended it.
            install_progress::image(experiment.asr_progress());
        }
        if stamp.wrapping_sub(*reported) >= REPORT_SECONDS * host::COUNTER_HZ {
            if let Some(line) = restore
                .as_ref()
                .and_then(|experiment| experiment.asr_report())
            {
                output::arguments(format_args!("{line}\n"));
            }
            match network.as_mut() {
                Some(network) => network.report(),
                None => network::report_absent(),
            }
            power.disks().report(*tsc_hz);
            if let Some(audio) = audio.as_mut() {
                audio.report();
            }
            *reported = stamp;
        }
        lap.end_turn(now);
        match turn.ended() {
            Some((part, _)) => {
                *next = part;
                false
            }
            // Frames the budget left: the next turn starts at the network,
            // and the host stays starved so that it follows at the next
            // slice, as a step that left parts does. Bluetooth packets the
            // budget left come back at that turn too.
            None if network_cut || bluetooth_cut => {
                *next = NETWORK;
                false
            }
            None => true,
        }
    }
}

/// The parts of a service, timed for [`report`].
#[derive(Clone, Copy)]
enum Part {
    /// The restore source's read ahead.
    Read,
    Restore,
    /// The USB hosts' topology and attachment poll.
    Usb,
    Input,
    Network,
    Bluetooth,
    /// The NOR's stores and the power button.
    Nor,
    Log,
}

const PARTS: usize = 8;
const NAMES: [&str; PARTS] = [
    "read",
    "restore",
    "usb",
    "input",
    "network",
    "bluetooth",
    "nor",
    "log",
];

/// The longest each part took since the last [`report`], in counter ticks.
static LONGEST: [AtomicU64; PARTS] = [const { AtomicU64::new(0) }; PARTS];
/// The time each part took in all since the last [`report`], in counter ticks.
static TOTAL: [AtomicU64; PARTS] = [const { AtomicU64::new(0) }; PARTS];
/// Services since the last report: by a waiting PE and by the boot PE.
static SERVICES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The parts that held a PE for [`SLOW_MILLIS`], each reported in a line of
/// its own a few times a boot at most ([`SlowParts`]).
static SLOW: SlowParts<PARTS> = SlowParts::new();

/// How long one part of one service turn may take before it is named in a
/// line of its own: a fifth of what XNU's watchdog allows one exit.
const SLOW_MILLIS: u64 = 100;

/// The parts whose own time kept guest work waiting for their PE past
/// [`LATE_MILLIS`], each reported a few times a boot at most, apart from
/// the slow ones.
static LATE: SlowParts<PARTS> = SlowParts::new();

/// The turns at whose parts' ends guest work had waited past
/// [`LATE_MILLIS`] although no part's own time covered it: the wait began
/// in the host's work before them. Reported as [`LATE`] is.
static LATE_TURNS: SlowParts<1> = SlowParts::new();

/// How long guest work (an interrupt the serving PE takes, or its own
/// timer that can fire) may wait for one part before the part is named
/// although it was not slow: the stall limit after which the shared count
/// holds for that PE (`clock`).
const LATE_MILLIS: u64 = 50;

/// When the running part started, and this core's posted pumps' ticks then
/// (`gpu::posted_ticks_here`), in a turn of the kind [`serve`] was asked for,
/// on the PE `watch` looks after; the longest wait of guest work no part's
/// own time covered in this turn.
struct Lap<'a> {
    started: u64,
    pumped: u64,
    tsc_hz: u64,
    boot: bool,
    step: bool,
    watch: &'a GuestWatch,
    turn_late: Option<(Pending, u64)>,
    /// This core's SMI count when the turn began (`pmu::smi_count`), for a
    /// slow part's line: SMIs taken in the turn are firmware time.
    smis: Option<u64>,
}

impl<'a> Lap<'a> {
    fn new(tsc_hz: u64, boot: bool, step: bool, watch: &'a GuestWatch) -> Self {
        Self {
            started: host::rdtsc(),
            pumped: super::gpu::posted_ticks_here(),
            tsc_hz,
            boot,
            step,
            watch,
            turn_late: None,
            smis: host::pmu::smi_count(),
        }
    }

    /// The turn that began at TSC `began` ends: a wait of guest work that
    /// no part's own time covered is reported once for the turn, with the
    /// turn's length, so a wait longer than the turn shows that it began in
    /// the host's work around it.
    fn end_turn(&self, began: u64) {
        let Some((pending, waited)) = self.turn_late else {
            return;
        };
        if !LATE_TURNS.worth(0, waited, host::COUNTER_HZ / 1000 * LATE_MILLIS) {
            return;
        }
        let turn = host::rdtsc().wrapping_sub(began);
        output::arguments(format_args!(
            "HOST SERVICE LATE turn_us={} boot={} step={} pe={} guest={} late_us={}\n",
            u128::from(turn) * 1_000_000 / u128::from(self.tsc_hz.max(1)),
            self.boot,
            self.step,
            self.watch.pe(),
            pending.name(),
            u128::from(waited) * 1_000_000 / u128::from(host::COUNTER_HZ),
        ));
    }

    fn part(&mut self, part: Part) {
        self.part_of(part, |_| String::new());
    }

    /// The running part ended; `detail` says where its time went, given
    /// the ticks it took, when the part is reported as slow.
    fn part_of(&mut self, part: Part, detail: impl FnOnce(u64) -> String) {
        let now = host::rdtsc();
        // The posted pumps a part ran between its device polls are the
        // pump's time (`GPU PUMP`), not the part's.
        let pumped = super::gpu::posted_ticks_here().wrapping_sub(self.pumped);
        let took = now.wrapping_sub(self.started).saturating_sub(pumped);
        LONGEST[part as usize].fetch_max(took, Ordering::Relaxed);
        TOTAL[part as usize].fetch_add(took, Ordering::Relaxed);
        // The guest work that waited for this PE as the part ended: the part
        // is named when it was slow, or when its own time kept that work
        // waiting past the stall limit, with what waited and how long. A
        // wait its time did not cover goes to the turn's line
        // ([`Self::end_turn`]).
        let waited = self.watch.waited(host::fresh_counter());
        let slow = SLOW.worth(part as usize, took, self.tsc_hz / 1000 * SLOW_MILLIS);
        let took_counts = (u128::from(took) * u128::from(host::COUNTER_HZ)
            / u128::from(self.tsc_hz.max(1))) as u64;
        let late = match (
            waited,
            blame(
                waited.and_then(|(_, ticks)| ticks),
                took_counts,
                host::COUNTER_HZ / 1000 * LATE_MILLIS,
            ),
        ) {
            (_, Late::Part(covered)) => LATE.worth(
                part as usize,
                covered,
                host::COUNTER_HZ / 1000 * LATE_MILLIS,
            ),
            (Some((pending, _)), Late::Turn(ticks)) => {
                if self.turn_late.is_none_or(|(_, longest)| ticks > longest) {
                    self.turn_late = Some((pending, ticks));
                }
                false
            }
            _ => false,
        };
        if slow || late {
            let guest = match waited {
                None => String::from(" guest=-"),
                Some((pending, None)) => format!(" guest={}", pending.name()),
                Some((pending, Some(ticks))) => format!(
                    " guest={} late_us={}",
                    pending.name(),
                    u128::from(ticks) * 1_000_000 / u128::from(host::COUNTER_HZ)
                ),
            };
            // The SMIs from the turn's start to this part's end.
            let smis = self
                .smis
                .zip(host::pmu::smi_count())
                .map(|(before, after)| {
                    format!(" turn_smis={}", stela_boot_core::smi::taken(before, after))
                })
                .unwrap_or_default();
            output::arguments(format_args!(
                "HOST SERVICE SLOW part={} us={} boot={} step={} pe={}{guest}{}{smis}\n",
                NAMES[part as usize],
                u128::from(took) * 1_000_000 / u128::from(self.tsc_hz.max(1)),
                self.boot,
                self.step,
                self.watch.pe(),
                detail(took),
            ));
        }
        // A posted GPU call waits for the boot CPU, not for the remaining
        // parts; the pump's time is no part's.
        super::gpu::pump_posted();
        self.started = host::rdtsc();
        self.pumped = super::gpu::posted_ticks_here();
    }
}

/// A single completed turn, so its phases cannot come from different PEs
/// or different services. The outer service owner serializes access.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
pub(super) struct InputTurn {
    start: u64,
    usb_done: u64,
    pub(super) led_done: u64,
    read_done: u64,
    delivery_entered: u64,
    end: u64,
    pub(super) led_changed: bool,
    pub(super) devices: usize,
    reports: usize,
    boot: bool,
}

#[cfg(feature = "diagnostics")]
impl InputTurn {
    fn duration(&self) -> u64 {
        self.end.wrapping_sub(self.start)
    }

    fn report(&self, tsc_hz: u64) -> String {
        let us = |ticks| u128::from(ticks) * 1_000_000 / u128::from(tsc_hz.max(1));
        let delivery_entry = if self.reports == 0 {
            0
        } else {
            self.delivery_entered.wrapping_sub(self.read_done)
        };
        format!(
            " input_turn_us={} input_turn_boot={} input_usb_us={} \
             input_led_us={} input_led_changed={} input_read_us={} \
             input_devices={} input_delivery_us={} \
             input_delivery_entry_us={} input_reports={}",
            us(self.duration()),
            self.boot,
            us(self.usb_done.wrapping_sub(self.start)),
            us(self.led_done.wrapping_sub(self.usb_done)),
            self.led_changed,
            us(self.read_done.wrapping_sub(self.led_done)),
            self.devices,
            us(self.end.wrapping_sub(self.read_done)),
            us(delivery_entry),
            self.reports,
        )
    }
}

/// The service, which one core at a time holds.
struct Slot {
    held: AtomicBool,
    service: UnsafeCell<Option<Service>>,
}

// SAFETY: only the core that set `held` reaches the service, so the state
// its parts share through `Rc` or `RefCell` is never touched by two cores
// at once; their devices are reached through their controllers' registers
// and locks, from any core.
unsafe impl Sync for Slot {}

static SLOT: Slot = Slot {
    held: AtomicBool::new(false),
    service: UnsafeCell::new(None),
};

/// The counter when the host was last served.
static SERVED: AtomicU64 = AtomicU64::new(0);

/// Run `f` on the service while this core holds it; `None` while another
/// does.
fn hold<R>(f: impl FnOnce(&mut Option<Service>) -> R) -> Option<R> {
    if SLOT
        .held
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return None;
    }
    // SAFETY: `held` gives this core the only reference.
    let result = f(unsafe { &mut *SLOT.service.get() });
    SLOT.held.store(false, Ordering::Release);
    Some(result)
}

/// What a lid change asks of the guest with `--lid-sleep`: a close a
/// System Sleep on the keyboard's System Control interface, an open the
/// power button's wake where the guest sleeps. One line for each.
fn lid_request(devices: &mut stela_soc::machine::AppleDevices, request: super::lid::Request) {
    match request {
        super::lid::Request::Sleep => match devices.system_sleep() {
            Ok(()) => output::arguments(format_args!(
                "POWER lid closed: asked macOS to sleep (HID System Sleep)\n"
            )),
            Err(error) => output::arguments(format_args!(
                "POWER lid closed: the sleep request was refused: {error}\n"
            )),
        },
        super::lid::Request::Wake if devices.asleep() => {
            match devices
                .power_button(true)
                .and_then(|()| devices.power_button(false))
            {
                Ok(()) => output::arguments(format_args!(
                    "POWER lid open: woke the guest with its power button\n"
                )),
                Err(error) => output::arguments(format_args!(
                    "POWER lid open: the wake was refused: {error}\n"
                )),
            }
        }
        super::lid::Request::Wake => {}
    }
}

/// Give the service its interfaces for the run.
pub(super) fn install(service: Service) {
    let mut service = Some(service);
    while hold(|slot| *slot = service.take()).is_none() {
        core::hint::spin_loop();
    }
}

/// Serve the host unless another core is serving it; `boot` when the boot
/// PE serves it. A `step` serves only for about [`STEP_MICROS`]: its core
/// runs guest code that no other core can, and every PE's time waits for it.
/// The turn ends at its next part once `watch` finds guest work for the
/// serving PE (`Machine::guest_watch`), called within `Machine::serve_host`.
pub(super) fn serve(boot: bool, step: bool, watch: &GuestWatch) {
    // Give the boot processor the next turn when it must perform a native
    // shutdown; an AP may not consume that request or enter firmware for it.
    if !boot && SHUTDOWN.pending() {
        return;
    }
    // An interrupt from now on is one the waiting PE should take instead.
    if !boot {
        host::clear_interrupted();
    }
    let started = host::rdtsc();
    let served = hold(|slot| {
        let Some(service) = slot else {
            return false;
        };
        service.serve(boot, step, watch)
    });
    // Who served, for each one's share in the beat's line (`report`).
    if served.is_some() {
        let taker = if boot {
            Taker::Boot
        } else if super::host_core::here() {
            Taker::HostCore
        } else {
            Taker::Waiting
        };
        super::host_core::SHARES.add(taker, host::rdtsc().wrapping_sub(started));
    }
    // A step that left parts for the next keeps the host starved, so the
    // next step follows at the next slice.
    if served == Some(true) {
        SERVED.store(host::fresh_counter(), Ordering::Release);
        SERVICES[usize::from(boot)].fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether no PE has served the host for [`STARVED_MILLIS`], or for
/// [`REQUESTED_MILLIS`] with a device's request `requested`.
pub(super) fn starved(requested: bool) -> bool {
    if SHUTDOWN.pending() {
        return true;
    }
    let millis = if requested {
        REQUESTED_MILLIS
    } else {
        STARVED_MILLIS
    };
    // Stored by whichever core served last: the corrected count, which
    // every core reads alike.
    host::fresh_counter().wrapping_sub(SERVED.load(Ordering::Acquire))
        >= host::COUNTER_HZ / 1000 * millis
}

/// The service, back from whichever core serves it, for the run's end.
pub(super) fn take() -> Option<Service> {
    loop {
        if let Some(service) = hold(Option::take) {
            return service;
        }
        core::hint::spin_loop();
    }
}

/// The services since the last report and the longest and total time each
/// part took.
pub(super) fn report(tsc_hz: u64) -> String {
    let services = SERVICES
        .each_ref()
        .map(|count| count.swap(0, Ordering::Relaxed));
    // Time cores waited for the host drivers, in total and at most, and the
    // longest hold with where it was taken.
    let (waited, longest, held, holder) = super::storage::host_drivers_waited(tsc_hz);
    let holder = holder.map_or(String::from("-"), |site| {
        format!("{}:{}", site.file(), site.line())
    });
    let mut line = format!(
        "services waiting={} boot={} host_drivers_waited_us={waited}/{longest} host_drivers_held_us={held}@{holder} undelivered_doorbells={} longest_us",
        services[0],
        services[1],
        host::undelivered_doorbells(),
    );
    for (name, longest) in NAMES.iter().zip(&LONGEST) {
        let ticks = longest.swap(0, Ordering::Relaxed);
        line.push_str(&format!(
            " {name}={}",
            u128::from(ticks) * 1_000_000 / u128::from(tsc_hz.max(1))
        ));
    }
    line.push_str(" total_us");
    for (name, total) in NAMES.iter().zip(&TOTAL) {
        let ticks = total.swap(0, Ordering::Relaxed);
        line.push_str(&format!(
            " {name}={}",
            u128::from(ticks) * 1_000_000 / u128::from(tsc_hz.max(1))
        ));
    }
    // Each taker's share of the time served, PE 0's among them, and the
    // host core's state and passes (`host_core`).
    line.push_str(&super::host_core::report(tsc_hz));
    // An in-flight service keeps its sample for the next report. Reporting
    // never waits for the owner or holds it while formatting.
    #[cfg(feature = "diagnostics")]
    if let Some(Some(turn)) = hold(|slot| slot.as_mut()?.input_peak.take()) {
        line.push_str(&turn.report(tsc_hz));
    }
    line
}
