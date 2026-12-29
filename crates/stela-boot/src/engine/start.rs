//! Engine start: from the loader's handoff to the first guest instruction, in
//! phases that each own what they start.

use super::*;
use crate::Result;
use alloc::string::ToString;
use stela_contracts::refuse;

use stela_boot_core::guest_timeouts::DEBUG_ACK_SECONDS;

/// The boot-args that scale XNU's lock timeouts for this host, each with a
/// leading space. They assume the modeled chip's cores; a slower host's
/// translated holders get that many times longer, by the clock this core
/// sustains as measured against its TSC at `tsc_hz` (`guest_timeouts`):
/// about 4 ms, before any AP or guest instruction runs. `--profile`
/// (`profile`) widens them further (`guest_timeouts::boot_lock_scale`).
pub(super) fn lock_timeout_arguments(tsc_hz: u64, profile: bool) -> String {
    use stela_boot_core::guest_timeouts::{
        MODELED_CORE_HZ, boot_lock_scale, lock_scale, lock_scale_arguments, measure_core_hz,
    };
    let core_hz = measure_core_hz(tsc_hz);
    super::speed::set_single_core_hz(core_hz);
    let scale = boot_lock_scale(core_hz, profile);
    output::arguments(format_args!(
        "GUEST TIMEOUTS lock_scale={scale} host_scale={} profile={profile} core_hz={core_hz} \
         tsc_hz={tsc_hz} modeled_hz={MODELED_CORE_HZ}\n",
        lock_scale(core_hz)
    ));
    lock_scale_arguments(scale)
}

/// The boot bundle `--preboot` names, built from the installed system on
/// `partition`: its macOS, its staged update or its recoveryOS.
fn from_disk(
    partition: alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>,
    options: &mut Options,
    adopt_ecid: bool,
    bluetooth: Option<stela_soc::machine::UsbBluetooth>,
    ethernet: Option<[u8; 6]>,
    tsc_hz: u64,
) -> Vec<(String, Vec<u8>)> {
    crate::status::begin("Reading macOS's boot files from its disk");
    // The kernel's text on the screen and on the debug UART, which the
    // boot log records, as setup's bundles have it. A stackshot or panic
    // waits for every PE to answer its debugger cross-call
    // (DebuggerXCallEnter), and a non-panic one panics "Debugger synch
    // pending" at the timeout. A press of the power button takes such a
    // stackshot: AppleM68Buttons' diagnostic chord (`stackshot-mask`, which
    // J473's tree leaves to the default, its one button). XNU's default is
    // 1,440,000 ticks (60 ms), short for PEs that answer at their next
    // exit, so this gives `DEBUG_ACK_SECONDS`, well inside the watchdog
    // mechanism a panic arms (`guest_timeouts`). Machine timeout boot-args are in picoseconds
    // (osfmk/kern/startup.h), converted to ticks only when overridden.
    // System sleep is not modeled, so `noidle` stops the idle timer that
    // would ask for it.
    // `bcom.feature.flags` 4 is the Wi-Fi driver's "no AWDL" (its feature
    // bit 2, `AppleBCMWLANCore::getCARD_CAPABILITIES`), which the modeled
    // chip does not have (`stela_soc::bcm4387`); nothing else reads it.
    // The guest's Bluetooth controller is a USB function on the native hub
    // (`stela_soc::usb::hci`), so the tree says the board's Bluetooth is on
    // USB: `/arm-io/bluetooth` `transport-encoding` 0, where J473's says 7
    // (PCIe). bluetoothd (26B123 0x10016e124) and BlueTool (0x100028f3c)
    // read that property and take the `bt-transport-override` boot-arg only
    // as an override of it, which then stays unset. On transport 0 BlueTool
    // boots the chip by matching the USB module by name and version, and
    // bluetoothd takes the chipset of Apple's internal module.
    let mut defaults = boot_bundle::Options {
        ecid: options.ecid,
        boot_command: options.boot_command,
        boot_args: format!(
            "-v serial=3 serial-device-name=uart0 ml-timeout-debug-ack={} noidle=1 \
             bcom.feature.flags=0x4",
            stela_boot_core::guest_timeouts::picoseconds(DEBUG_ACK_SECONDS)
        ),
        ..boot_bundle::Options::default()
    };
    if bluetooth.is_some() {
        defaults
            .overlay
            .push(stela_formats::boot_bundle::schema::OverlayProperty {
                path: "/arm-io/bluetooth".into(),
                property: "transport-encoding".into(),
                value: 0u32.to_le_bytes().to_vec(),
            });
    }
    defaults
        .boot_args
        .push_str(&lock_timeout_arguments(tsc_hz, options.profile));
    // A slower host's first boot after an install outlasts the registry
    // quiesce wait that panics by default (`guest_timeouts::IOKIT_DEBUG`).
    defaults
        .boot_args
        .push_str(&stela_boot_core::guest_timeouts::iokit_debug_argument());
    // The automatic Metal plugin repair NVRAM asked for is the manual
    // remedy's boot: single-user, filesystem protection off.
    let maintenance_write = options.maintenance_write || options.bundle_repair;
    let single_user = options.single_user || options.bundle_repair;
    if maintenance_write {
        // CSR_ALLOW_UNRESTRICTED_FS; the kext grant and other policy bits stay separate.
        defaults.security.sip_bits |= 2;
        output::arguments(format_args!(
            "MAINTENANCE filesystem protection disabled for this boot ({})\n",
            if options.maintenance_write {
                "--maintenance-write"
            } else {
                "the automatic Metal plugin repair"
            }
        ));
    }
    if single_user {
        defaults.boot_args.push_str(" -s");
    }
    bundle_repair::boot(if options.bundle_repair {
        stela_boot_core::bundle_repair::Boot::Repair
    } else if options.single_user {
        stela_boot_core::bundle_repair::Boot::SingleUser
    } else {
        stela_boot_core::bundle_repair::Boot::Normal
    });
    let mut ecid = options.ecid;
    let result = if options.upgrade {
        bundle::upgrade_from_disk(partition, options.boot_volume, &defaults)
    } else if let Some(kind) = options.recovery {
        bundle::recovery_from_disk(partition, kind, options.boot_volume, &defaults)
    } else {
        let kexts = gpu::kexts(options.hosted_reims_irq.is_some());
        let request = installed::Request {
            volume: options.boot_volume,
            kexts: &kexts,
            adopt_ecid,
            j473: installed::J473Devices {
                virtual_serials: true,
                ethernet,
                modeled_bt_hci: match bluetooth {
                    Some(stela_soc::machine::UsbBluetooth::Model(_)) => {
                        Some(stela_soc::usb::hci::model::address)
                    }
                    _ => None,
                },
            },
            ..installed::Request::default()
        };
        let mut defaults = defaults;
        if options.safe_boot {
            defaults.boot_args.push_str(" -x");
        }
        bundle::from_disk(partition, &request, &defaults).map(|(files, own)| {
            ecid = own;
            files
        })
    };
    if ecid != options.ecid {
        output::arguments(format_args!(
            "IDENTITY the installed macOS's boot ticket names another ECID than this USB's \
             options, which a USB made again has: this start uses the install's\n"
        ));
        options.ecid = ecid;
    }
    let files = result.unwrap_or_else(|error| {
        output::fatal(format_args!(
            "no boot bundle could be built from the Preboot volume: {error}"
        ))
    });
    let bytes: usize = files.iter().map(|(_, contents)| contents.len()).sum();
    crate::status::done(&format!("{} MB", bytes.div_ceil(1 << 20)));
    files
}

/// Engine-phase entry, called by the loader on the window stack.
pub extern "sysv64" fn entry(handoff: u64) -> ! {
    let Started {
        handoff,
        mut options,
        host_firmware,
        native_processors,
    } = start(handoff);
    let mut host = open_host(handoff, &mut options, host_firmware, native_processors);
    let storage = open_storage(handoff, &options, &mut host);
    // A single-user boot is a console, which draws through no GPU; without
    // one it gives macOS no Metal device (`System::hides_agx`).
    if options.boots_macos()
        && !options.single_user
        && !options.bundle_repair
        && host.devices.hosted_reims.is_none()
        && let Some(reason) = gpu::no_metal_device()
    {
        // An Intel GPU whose GuC failed starts without it next time.
        #[cfg(feature = "intel")]
        if let Some(stop) = gpu::intel_guc::second_start() {
            output::fatal(format_args!(
                "{stop}. macOS cannot run without a GPU: {reason}"
            ));
        }
        output::fatal(format_args!("macOS cannot run without a GPU: {reason}"));
    }
    let boot = Boot {
        handoff,
        options: &options,
        native_processors,
    };
    #[cfg(feature = "diagnostics")]
    if options.native_bootstrap_check || options.native_shared_check {
        let _ = start_processors(boot, &mut host);
        output::fatal("native processor diagnostic returned");
    }
    run_guest(boot, host, storage)
}

/// The part of the engine heap that holes cannot take from large requests.
const HEAP_RESERVE_SHARE: usize = 16;

/// What every phase after the host's reads: the loader's handoff,
/// `stela.cfg` and the validated physical processors.
#[derive(Clone, Copy)]
struct Boot<'a> {
    handoff: &'static Handoff,
    options: &'a Options,
    native_processors: Option<&'static crate::native_smp::firmware::Capture>,
}

/// The engine's own start: its interrupts, heap, entropy and screen taken,
/// `stela.cfg` parsed and the physical processors validated.
struct Started {
    handoff: &'static Handoff,
    options: Options,
    host_firmware: Option<alloc::sync::Arc<stela_drivers::firmware::Catalog>>,
    native_processors: Option<&'static crate::native_smp::firmware::Capture>,
}

/// This processor's GS base, which names it to a device's start budget:
/// devices start after the host record is installed, so the starting
/// processor's base is its own record, which no other processor's base
/// equals. Read only once an armed budget has passed.
fn processor_gs() -> u64 {
    // SAFETY: read-only architectural CPL0 GS context, not device MMIO.
    unsafe { crate::cpu::msr::GS_BASE.read() }
}

/// A driver starts on `device`: the boot log names it before the start
/// begins, so a start that never ends leaves its culprit in the record the
/// USB log receives when it resumes, and the screen's step shows it. Each
/// has the step watchdog's whole time, as each has its start's
/// (`stela_driver_base::budget::renew`).
fn device_starting(device: &str) {
    super::step_watchdog::progress();
    output::arguments(format_args!("HOST DEVICE {device} start\n"));
    crate::status::progress(device);
}

fn start(handoff: u64) -> Started {
    output::disable_firmware_console();
    // SAFETY: the first engine code; interrupts are off and nothing else runs.
    unsafe { interrupts::install(interrupts::interrupt) };
    // SAFETY: the loader wrote the handoff page and passed its physmap address.
    let handoff = unsafe { &*(handoff as *const Handoff) };
    if handoff.magic != MAGIC {
        output::fatal("engine handoff has the wrong magic");
    }
    // Before any output or console input: this image's copy has not looked
    // at COM1.
    crate::serial::adopt(handoff.serial_present);
    // From here a stop the USB's log cannot keep leaves its record in the
    // firmware; an earlier one has only the screen.
    crate::stop_record::arm(handoff.stop_record, Some(handoff.root));
    crate::stop_record::set_regions(&handoff.runtime_regions);
    layout::set(handoff.placement);
    // Before this image's first line: the loader's lines that no log stored.
    let lines = handoff
        .loader_lines
        .bytes
        .min(stela_boot_core::loader_lines::BYTES as u64) as usize;
    // SAFETY: the loader wrote these bytes in the handoff allocation's
    // tail, which the physmap keeps mapped like the handoff itself.
    output::carry_loader_lines(unsafe {
        core::slice::from_raw_parts(
            layout::physical(handoff.loader_lines.physical) as *const u8,
            lines,
        )
    });
    // Use the physmap directly: its CPU and physical bases have the
    // same alignment phase. A separately placed heap alias cannot in general
    // satisfy higher-order CPU/physical page alignment simultaneously.
    let heap = layout::physical(handoff.heap.physical);
    // SAFETY: this reserved heap is unused and its RW+NX physmap is shared by
    // every native root for the complete engine lifetime.
    unsafe { crate::ALLOCATOR.initialize(heap as *mut u8, handoff.heap.bytes as usize) };
    crate::ALLOCATOR.reserve_tail(handoff.heap.bytes as usize / HEAP_RESERVE_SHARE);
    output::keep_stop_reserve();
    super::large_blocks::install();
    // Before any user of the rate: this image's copy has not been found.
    crate::firmware::adopt_tsc(
        handoff.tsc_hz,
        handoff.tsc_source,
        handoff.tsc_tolerance_ppm,
    );
    crate::firmware::adopt_pm_timer_port(handoff.pm_timer_port);
    let previous = handoff
        .previous_boot
        .bytes
        .min(stela_boot_core::running_record::TAIL_BYTES as u64) as usize;
    // SAFETY: as for the loader's lines above.
    crate::stop_record::adopt_previous_boot(unsafe {
        core::slice::from_raw_parts(
            layout::physical(handoff.previous_boot.physical) as *const u8,
            previous,
        )
    });
    // The screen first: a freeze or a stop between the loader's last step
    // and the engine's screen showed only that step, finished, with nothing
    // named (a Latitude E5470 on 0.6.5). From here each part names itself,
    // drawn whole before it starts (`status::progress_shown`).
    crate::status::set_clock(handoff.tsc_hz);
    crate::status::take_screen(
        handoff
            .screen
            .map(|screen| screen.relocated(layout::physical(screen.base as u64) as usize)),
    );
    crate::status::replay(&handoff.history[..handoff.history_bytes]);
    crate::status::begin("Starting Stambha's engine");
    crate::status::progress_shown("memory");
    // SAFETY: this loader-owned private seed is held in the shared physmap,
    // exclusively consumed here before any native service is published.
    if let Err(error) = unsafe { crate::random::initialize(handoff.random_seed) } {
        output::arguments(format_args!("HOST entropy unavailable: {error:?}\n"));
    }
    // SAFETY: this phase owns that reserved heap and kept WB mapping.
    unsafe {
        crate::native_memory::initialize(
            heap as usize,
            handoff.heap.physical,
            handoff.heap.bytes as usize,
            layout::physical(0),
        )
    };
    crate::native_memory::set_gpu_share(
        handoff.gpu_share,
        handoff.gpu_pages,
        handoff.gpu_pages_held,
        handoff.heap.bytes,
    );
    crate::native_memory::retain_arenas(handoff.gpu_arena_keep);
    crate::native_memory::set_low_memory(handoff.host_ram.free);
    // SAFETY: original private reservation held in the shared physmap, before
    // any remapper or AP has started.
    if let Err(error) = unsafe { crate::native_memory::initialize_amd_tables(handoff.amd_tables) } {
        output::arguments(format_args!(
            "HOST AMD-Vi table memory unavailable: {error:?}\n"
        ));
    }
    // SAFETY: as the AMD-Vi tables': the loader's private reservation, held
    // in the shared physmap and outside guest RAM, before any driver starts.
    if let Err(error) = unsafe { crate::native_memory::initialize_low_dma(handoff.low_dma) } {
        output::arguments(format_args!("HOST LOW DMA memory unavailable: {error:?}\n"));
    }
    crate::status::progress_shown("firmware files");
    // SAFETY: loader-reserved immutable pages, kept in every shared-window
    // physmap; metadata and Arc are created in this active engine allocator.
    let host_firmware = unsafe { crate::host_firmware::after_ebs(&handoff.host_firmware) }
        .unwrap_or_else(|error| output::fatal(error));
    // Before any AP agrees with the BSP through a software offset: from
    // then on the drivers' times and deadlines read the BSP's counter on
    // every core, as the engine's own reads do, and never one earlier than
    // another core already took.
    stela_drivers::on_counter(super::host::device_counter);
    stela_drivers::on_wait(crate::status::tick);
    stela_drivers::on_work(device_starting);
    stela_drivers::budget::on_processor(processor_gs);
    crate::status::progress_shown("settings");
    crate::host_inventory::restore(&handoff.host[..handoff.host_bytes.min(handoff.host.len())]);
    output::arguments(format_args!(
        "STAMBHA SYSTEM ENGINE window={:#x} placement={:?} tsc_hz={} guest_ranges={} \
         heap={}M code={}M pool={}M\n",
        layout::window(),
        handoff.placement,
        handoff.tsc_hz,
        handoff.guest_count,
        handoff.heap.bytes >> 20,
        handoff.code.bytes >> 20,
        handoff.pool.bytes >> 20,
    ));
    // SAFETY: the options were left allocated by the loader.
    let text = unsafe {
        core::slice::from_raw_parts(
            layout::physical(handoff.options.physical) as *const u8,
            handoff.options.bytes as usize,
        )
    };
    let mut options = match core::str::from_utf8(text)
        .map_err(|_| refuse!("stela.cfg is not UTF-8"))
        .and_then(Options::parse)
    {
        Ok(options) => options,
        Err(error) => output::fatal(error),
    };
    // Sound and the lent Bluetooth controller are on for every input boot
    // unless --no-audio or --no-bluetooth-lend; each falls back by itself.
    // An iPhone's USB tethering is on for every boot unless
    // --no-iphone-tethering.
    options.apply_feature_defaults();
    output::arguments(format_args!(
        "FEATURES sound {} Bluetooth lend {} iPhone tethering {}\n",
        if options.audio { "on" } else { "off" },
        if options.bluetooth_lend { "on" } else { "off" },
        if options.iphone_tethering {
            "on"
        } else {
            "off"
        },
    ));
    // Before any processor asks for its speed ([`ask_for_speed`]). A
    // low-power laptop's default is decided later (`balance_processors`).
    if options.cpu_balanced && !options.no_cpu_balanced {
        stela_boot_core::host_performance::INTEL_BALANCED
            .store(true, core::sync::atomic::Ordering::Relaxed);
    }
    // The GPU's own Linux backlight takes the brightness keys only when asked.
    if options.panel_backlight {
        stela_boot_core::panel_backlight::NATIVE.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    // PR #48's Intel bring-up reaches every CNVi Wi-Fi function, not the
    // 51f1 alone, only when asked; no device has started yet.
    if options.intel_wifi_wide {
        stela_drivers::net::wifi::intel::identity::WIDE
            .store(true, core::sync::atomic::Ordering::Relaxed);
    }
    // An Intel legacy ROM's Bluetooth is set up only when asked; no device has
    // started yet.
    if options.intel_bluetooth_rom {
        stela_drivers::bluetooth::intel::rom::ENABLED
            .store(true, core::sync::atomic::Ordering::Relaxed);
    }
    // Nor does the Wi-Fi of a Wireless-AC 3165 start unasked.
    stela_drivers::net::wifi::intel::gen1::enable(options.intel_wifi_7000);
    // A profile names the code holding the heap's blocks past the size
    // classes, not only its largest.
    if options.profile {
        super::large_blocks::track_profile();
    }
    crate::status::progress_shown("processors");
    // SAFETY: the loader handoff and all reservations stay pinned in the physmap.
    let native_processors = unsafe { crate::native_smp::validate(handoff, options.native_cores) }
        .unwrap_or_else(|error| output::fatal(error));
    if (options.native_bootstrap_check || options.native_shared_check)
        && options.native_cores.is_none()
    {
        output::fatal("native bootstrap check needs an explicit processor count");
    }
    Started {
        handoff,
        options,
        host_firmware,
        native_processors,
    }
}

/// The boot processor asks for full performance, then measures its class
/// (`HOST SPEED`). After [`start_platform`], as Linux's intel_pstate comes
/// after its ACPI processor _OSC: an interrupt of Intel's
/// hardware-controlled P-states goes to system management code until _OSC
/// bit 12 tells the firmware that the operating system takes it, and on
/// Skylake PCs that code froze (Linux a21211672c9a). Until then the other
/// processors are parked too, where an SMI that waits for every processor
/// returns. Asked as the engine's first act, as 0.6.5 did, a Latitude E5470
/// stopped there with nothing named. The APs ask when they are ready.
fn ask_for_speed() {
    let flags: u64;
    // SAFETY: reads RFLAGS and masks this processor's interrupts; the
    // branch below turns them on again only where they were on.
    unsafe { core::arch::asm!("pushfq", "pop {}", "cli", out(reg) flags) };
    // SAFETY: CPL0 on the boot processor, which runs PE 0, with interrupts
    // off and its descriptors installed, before any guest code; nothing
    // else writes its P-state registers.
    unsafe {
        stela_boot_core::host_performance::request_full_performance(
            &mut host::pmu::PerformanceRegisters,
        )
    };
    if flags & (1 << 9) != 0 {
        // SAFETY: interrupts were on when this function masked them.
        unsafe { core::arch::asm!("sti", options(nomem, nostack)) };
    }
    // Before any AP's class: this processor's caches, clock and memory.
    super::speed::calibrate_once();
}

/// The installed host with its platform and devices, and the guest's RAM
/// placed at the DRAM base its bundle was prepared for.
struct OpenedHost {
    owner: host::HostOwner,
    apic_hz: u64,
    /// The TSC origin every physical executor shares.
    tsc_base: u64,
    acpi: Option<&'static aml::HostAcpi>,
    /// The owned MMIO aperture, which the processor diagnostics check.
    #[cfg(feature = "diagnostics")]
    mmio: Option<&'static crate::native_mmio::Source>,
    devices: HostDevices,
    ram: Vec<RamRange>,
    /// The boot bundle `--preboot` built from the installed system.
    built: Option<Vec<(String, Vec<u8>)>>,
    /// Whether `--nor` keeps the machine state in the `--storage`
    /// partition's tail.
    state_in_storage: bool,
    /// Whether an install streams its remote image.
    remote_image: bool,
}

/// Install the host, start its platform and devices, and place the guest's
/// RAM.
fn open_host(
    handoff: &'static Handoff,
    options: &mut Options,
    host_firmware: Option<alloc::sync::Arc<stela_drivers::firmware::Catalog>>,
    native_processors: Option<&'static crate::native_smp::firmware::Capture>,
) -> OpenedHost {
    // The guest's RAM at the configured DRAM base. A bundle's own base is
    // read from its disk by the host drivers, which run after the host is
    // installed; the placements then move there (`HostOwner::place_ram`).
    let mut ram = guest_ram(handoff, options).unwrap_or_else(|error| output::fatal(error));
    let fixed_reims_host = if let Some(base) = options.hosted_reims_base
        && handoff.hosted_reims_region.bytes == stela_contracts::reims_hosted::REGION_BYTES
    {
        let apertures = stela_contracts::reims_hosted::Apertures::at(base)
            .unwrap_or_else(|| output::fatal("invalid hosted Reims guest address"));
        if ram.iter().any(|range| apertures.overlaps(range.guest, range.bytes)) {
            output::fatal("hosted Reims apertures overlap guest RAM");
        }
        // SAFETY: BSP at CPL0 with IF=0 and APs parked, before root_identity
        // capture and AP startup so every core adopts the WB MTRR.
        unsafe {
            crate::native_memory::ensure_writeback_mtrr(
                handoff.hosted_reims_region.physical,
                handoff.hosted_reims_region.bytes,
            )
        }
        .unwrap_or_else(|error| {
            output::fatal(format_args!(
                "hosted Reims BAR2 write-back MTRR refused: {error:?}"
            ))
        });
        ram.push(RamRange {
            guest: apertures.region,
            host: handoff.hosted_reims_region.physical,
            bytes: handoff.hosted_reims_region.bytes,
        });
        ram.sort_by_key(|range| range.guest);
        Some(handoff.hosted_reims_region.physical)
    } else {
        None
    };
    // The translation store the loader read, and its partition when the
    // pack can be rewritten.
    let translation_store = handoff.files[..handoff.file_count]
        .iter()
        .find(|file| file.name() == translations::FILE)
        // SAFETY: the store's file is read here alone, once, and its
        // region is the store's for the rest of the boot.
        .and_then(|file| translations::install(unsafe { bundle::contents_mut(file) }))
        .filter(|_| handoff.storage.present);
    // The previous translator's pack, which a first boot refills from.
    if let Some(file) = handoff.files[..handoff.file_count]
        .iter()
        .find(|file| file.name() == translations::PREVIOUS_FILE)
    {
        // SAFETY: the file is read here alone, once, and its region is the
        // refill's for the rest of the boot.
        translations::install_previous(unsafe { bundle::contents_mut(file) });
    }
    // The Metal device's stored pipelines, before any GPU opens.
    #[cfg(feature = "nvk")]
    if let Some(file) = handoff.files[..handoff.file_count]
        .iter()
        .find(|file| file.name() == super::pipelines::FILE)
    {
        super::pipelines::install(bundle::contents(file));
    }
    let fdr_placement = restore::inventory_file(handoff, stela_runtime::restore::fdr::FILE)
        .map(fdr::Placement::parse)
        .transpose()
        .unwrap_or_else(|error| output::fatal(&error));
    let fdr_partition = fdr_placement.as_ref().map(|placement| placement.partition);
    // `--nor` naming the `--storage` partition keeps the machine state in
    // that partition's tail (`pc::machine_state`): one device, split below.
    let state_in_storage = options.nor.is_some() && options.nor == options.storage;
    // Owned: the devices' start sets the laptop features in `options`.
    let owned_targets: Vec<Target> = options
        .storage
        .iter()
        .chain(options.restore_source.iter())
        .chain(options.nor.iter().filter(|_| !state_in_storage))
        .cloned()
        .collect();
    let targets: Vec<&Target> = owned_targets.iter().collect();
    #[cfg(feature = "diagnostics")]
    if options.audio_check.is_some() && !options.audio_own_hpet {
        output::fatal("the audio check requires an explicit --audio-own-hpet handoff");
    }
    let InstalledHost {
        owner: mut host_owner,
        apic_hz,
        tsc_base: native_tsc_base,
    } = install_host(handoff, options, &ram);
    let Platform {
        acpi: host_acpi,
        mmio: native_mmio,
        remappers,
        work: kernel_work,
    } = start_platform(handoff, &mut host_owner, options, native_processors);
    ask_for_speed();
    // The signing service is asked only during an install, so a boot that
    // installs nothing leaves the adapter to the guest. An install without a
    // medium partition also streams its remote image.
    let remote_image = options.install.is_some() && options.install_source.is_none();
    // macOS on the USB and Apple's answers to every signing request the
    // erase install makes: the install needs no network, so none is opened.
    // An update sends other requests and needs the signing server.
    let offline = options.install.is_some()
        && stela_runtime::restore::tss::staged::Use::of(
            restore::staged_answers(handoff).as_ref(),
            options.update_restore,
            remote_image,
        )
        .offline();
    if offline {
        output::arguments(format_args!(
            "INSTALL OFFLINE macOS and Apple's signing answers are on the USB; no network is opened\n"
        ));
    } else if options.install.is_some() {
        output::arguments(format_args!(
            "INSTALL NETWORK {}\n",
            match remote_image {
                true => "macOS downloads and Apple's signing server is asked during the install",
                false => "Apple's signing server is asked during the install",
            }
        ));
    }
    let wants_network = (options.install.is_some() && !offline) || options.network_check.is_some();
    let mut devices = start_devices(
        handoff,
        options,
        &Wanted {
            firmware: host_firmware.clone(),
            processors: native_processors,
            targets: &targets,
            store: translation_store,
            fdr: fdr_partition,
            network: wants_network,
        },
        host_acpi,
        &native_mmio,
        remappers,
        kernel_work
            .as_ref()
            .copied()
            .map_err(alloc::string::String::as_str),
    );
    remappers.report_faults();
    // An install without staged signing answers cannot finish without
    // Apple's signing server: stop before the restore changes the Mac's
    // disk, not at its first signing request.
    if options.install.is_some()
        && let Some(Err(reason)) = &devices.host_network
    {
        // The network step's lines name each adapter; the one stop line
        // reads them as sentences.
        output::fatal(stela_runtime::restore::tss::no_network(
            remote_image,
            &reason.to_string().replace('\n', " "),
        ));
    }
    // An installed macOS starts only as the machine it was installed as,
    // which its machine state names; the USB's `--ecid` is its own, for the
    // installs it makes, and differs when the USB was made again since.
    let mut named = false;
    if devices.preboot.is_some() && options.install.is_none() && options.nor.is_some() {
        let at = match state_in_storage {
            true => 0,
            false => {
                usize::from(options.storage.is_some())
                    + usize::from(options.restore_source.is_some())
            }
        };
        let recorded = devices
            .services
            .get_mut(at)
            .and_then(|device| nor::recorded_ecid(&mut **device, state_in_storage));
        named = recorded.is_some();
        if let Some(recorded) = recorded
            && options.ecid != Some(recorded)
        {
            output::arguments(format_args!(
                "IDENTITY the installed macOS's machine state names another ECID than this \
                 USB's options, which a USB made again has: this start uses the install's\n"
            ));
            options.ecid = Some(recorded);
        }
    }
    // A machine state from before it named its ECID: the system's own boot
    // ticket names it.
    let adopt_ecid = !named && options.install.is_none();
    // An unfinished update's journal is settled before the disk is read.
    if options.undo_journal.is_some() {
        devices.preboot = devices.preboot.take().map(super::update::settle);
    }
    let built = devices.preboot.take().map(|partition| {
        from_disk(
            partition,
            options,
            adopt_ecid,
            devices
                .host_bluetooth
                .as_ref()
                // Only classify the controller for the device tree. The NOR
                // address is available later, when the USB device is placed.
                .map(|bluetooth| bluetooth.kind(None)),
            devices
                .guest_network
                .as_ref()
                .map(|network| network.mac().0),
            handoff.tsc_hz,
        )
    });
    // A system boots as the board it was installed on: libignition finds its
    // Cryptex1 tickets by that board's model.
    if options.bundle || built.is_some() {
        let files = &handoff.files[..handoff.file_count];
        let manifest = bundle::manifest(files, built.as_deref()).unwrap_or_else(|error| {
            output::fatal(format_args!(
                "the boot bundle's manifest could not be read: {error}"
            ))
        });
        options.development_board = manifest
            .target
            .is_some_and(|target| target.device_class.ends_with("dev"));
        // A bundle runs at the DRAM base it was prepared for, its SoC's.
        if options.bundle && !options.dram_explicit {
            let base = manifest.options.dram_base;
            if !base.is_multiple_of(LARGE) {
                output::fatal("the bundle's DRAM base is not 2 MiB aligned");
            }
            options.dram_base = base;
        }
    }
    ram::place_except_host(&mut ram, options.dram_base, fixed_reims_host);
    host_owner
        .place_ram_except_host(options.dram_base, fixed_reims_host)
        .unwrap_or_else(|error| output::fatal(error));
    for range in &ram {
        if Some(range.host) == fixed_reims_host {
            output::arguments(format_args!(
                "GUEST Reims RAM pa={:#x} bytes={:#x} host={:#x}\n",
                range.guest, range.bytes, range.host
            ));
        } else {
            output::arguments(format_args!(
                "GUEST DRAM pa={:#x} bytes={:#x} host={:#x}\n",
                range.guest, range.bytes, range.host
            ));
        }
    }
    #[cfg(feature = "diagnostics")]
    if let Some(url) = &options.network_check {
        let Some(Ok(network)) = &devices.host_network else {
            output::fatal("the network check failed")
        };
        // Any HTTP status proves the path end to end; only a transport
        // failure (link, DHCP, DNS, TCP, malformed reply) fails the check.
        let checked = network.0.borrow_mut().post_url(url, &[], "text/plain", b"");
        match checked {
            Ok(body) => {
                output::arguments(format_args!(
                    "NETWORK CHECK body bytes={} sha256={}\n",
                    body.len(),
                    stela_formats::sha256(&body)
                ));
                output::arguments(format_args!("NETWORK CHECK passed\n"))
            }
            Err(stela_runtime::net::NetError::Status(_)) => {
                output::arguments(format_args!("NETWORK CHECK passed\n"))
            }
            Err(error) => output::fatal(format_args!("the network check failed: {error}")),
        }
    }
    OpenedHost {
        owner: host_owner,
        apic_hz,
        tsc_base: native_tsc_base,
        acpi: host_acpi,
        #[cfg(feature = "diagnostics")]
        mmio: native_mmio,
        devices,
        ram,
        built,
        state_in_storage,
        remote_image,
    }
}

/// The guest's storage, its restore source and its machine state.
struct Storage {
    /// What backs the guest's ANS namespaces.
    backing: Option<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
    /// The restore host's IPSW.
    source: Option<restore::Source>,
    host_nor: Option<nor::HostNor>,
    nor_image: Option<stela_soc_data::nor::Image>,
    nvram: Option<stela_formats::boot_bundle::Nvram>,
    sep_state: Option<stela_soc::machine::sep_state::Location>,
    board_flash: Option<nor::BoardFlash>,
}

/// Open the guest's storage, the restore source and the machine state from
/// the partitions the host devices opened.
fn open_storage(handoff: &'static Handoff, options: &Options, host: &mut OpenedHost) -> Storage {
    let OpenedHost {
        devices:
            HostDevices {
                ref mut services,
                ref mut medium,
                ref host_network,
                ..
            },
        state_in_storage,
        remote_image,
        ..
    } = *host;
    let medium = medium.take();
    // The restore client's signing-server transport (`restore::tss`) and a
    // remote install image share `host_network`; it lives for the whole run.
    let mut services = core::mem::take(services).into_iter();
    let backing = options.storage.as_ref().map(|_| services.next().unwrap());
    let backing = backing.or_else(|| {
        let bytes = options.storage_ram?;
        let disk = stela_drivers::block::Volatile::new("STELARAM", bytes, RAM_STORAGE_LIMIT)
            .unwrap_or_else(|error| {
                output::fatal(format_args!(
                    "the RAM-backed storage could not be made: {error}"
                ))
            });
        output::arguments(format_args!(
            "STORAGE volatile: {bytes:#x} bytes of engine memory back the ANS namespaces, \
             at most {RAM_STORAGE_LIMIT:#x} written; nothing persists\n"
        ));
        Some(alloc::boxed::Box::new(disk)
            as alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>)
    });
    let source = options
        .restore_source
        .as_ref()
        .map(|_| services.next().unwrap());
    // The restore host's IPSW: the study's raw extent, the install medium's
    // pieces, found through FAT32 and joined, or the remote image.
    let source = match (source, medium) {
        (Some(partition), _) => Some(
            restore::inventory(handoff)
                .and_then(|manifest| restore::Source::extent(partition, manifest.source.bytes)),
        ),
        (None, Some(partition)) => Some(restore::inventory(handoff).and_then(|manifest| {
            let path = options.install.as_deref().unwrap_or_default();
            let directory = path
                .rsplit_once('\\')
                .map_or("", |(directory, _)| directory);
            let hashes = restore::inventory_file(handoff, crate::system::INSTALL_PIECES_FILE)
                .ok_or(refuse!("the install medium's piece hashes were not loaded"))?;
            crate::status::begin("Finding the macOS install files on the USB");
            let read_ahead = options
                .medium_read_ahead
                .unwrap_or(restore::READ_AHEAD_DEPTH);
            let opened = install::open(partition, &manifest, directory, hashes, read_ahead)?;
            crate::status::done("");
            let (bound, ahead) = (opened.read_bound(), opened.read_ahead());
            Ok(restore::Source::partition(opened, bound, ahead))
        })),
        (None, None) if remote_image => Some(restore::inventory(handoff).and_then(|manifest| {
            if let Some(depth) = options.medium_read_ahead {
                output::arguments(format_args!(
                    "INSTALL MEDIUM read-ahead {depth} ignored (--medium-read-ahead): the image \
                     comes over the network, whose ranges are read ahead as before\n"
                ));
            }
            let network = match &host_network {
                Some(Ok(network)) => network.clone(),
                Some(Err(reason)) => return Err(reason.clone()),
                None => unreachable!("a remote install opens the host network"),
            };
            Ok(restore::Source::remote(remote::Remote::new(
                network, &manifest,
            )?))
        })),
        (None, None) => None,
    }
    .map(|source| {
        source.unwrap_or_else(|error| {
            output::fatal(format_args!(
                "the restore source could not be opened: {error}"
            ))
        })
    });
    let (backing, nor) = match backing {
        Some(partition) if state_in_storage => {
            // The Mac's disk and its machine state go back together.
            let partition = match options.undo_journal.is_some() {
                true => super::update::guard(
                    partition,
                    options.update_restore,
                    restore::inventory(handoff)
                        .ok()
                        .map(|manifest| manifest.product_build.clone())
                        .as_deref(),
                ),
                false => partition,
            };
            let (namespace, state) = nor::split(partition);
            (Some(namespace), Some(state))
        }
        backing => (
            backing,
            options.nor.as_ref().map(|_| services.next().unwrap()),
        ),
    };
    // The host disk's I/O for the ANS model, and only for it, runs outside
    // the devices' lock the model takes its commands under
    // (`storage::stage`); the machine state's waits stay on the disk itself.
    let backing = backing.map(|disk| match options.storage {
        Some(_) => super::storage::stage(disk),
        None => disk,
    });
    let nor = nor.map(|device| {
        crate::status::begin(&format!(
            "Opening the machine state on {}",
            device.identity().model
        ));
        let mut opened = nor::HostNor::open(device);
        crate::status::done("");
        // Before macOS starts: its `seputil` ends without a reason on a
        // machine that is not the one it was installed as, and the kernel
        // panics on that.
        if options.install.is_none()
            && let Some(ecid) = options.ecid
            && let Ok(stela_soc::machine::sep_state::Owner::Other(_)) =
                stela_soc::machine::sep_state::owner(&opened.3, ecid)
        {
            output::fatal(
                "this macOS was installed by a Stambha USB with another machine identity (ECID) \
                 than this USB's, and neither its machine state nor its boot ticket names the \
                 one it was installed as. Start it with the USB that installed it, or run \
                 Install macOS, which replaces it.",
            );
        }
        bundle_repair::nvram(&opened.2.proxy);
        bundle_repair::take(&mut opened.0, &mut opened.1, &mut opened.2);
        opened
    });
    let (host_nor, nor_image, nvram, sep_state, board_flash) = match nor {
        Some((host_nor, image, nvram, sep_state, board_flash)) => (
            Some(host_nor),
            Some(image),
            Some(nvram),
            Some(sep_state),
            board_flash,
        ),
        None => (None, None, None, None, None),
    };
    Storage {
        backing,
        source,
        host_nor,
        nor_image,
        nvram,
        sep_state,
        board_flash,
    }
}

/// The other host processors, started and parked, and the boot
/// processor's local APIC that signals them.
struct Processors {
    executors: crate::native_smp::executor::Executors,
    sender: crate::apic::Apic,
}

/// The package's power budget in milliwatts, zero where none was read, and
/// the FADT's profile, `u32::MAX` without one: what [`start_platform`] read
/// for [`balance_processors`].
static PACKAGE_BUDGET: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PM_PROFILE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);

/// Make the balanced HWP request on the boot processor, and have every
/// processor that starts later make it. Only on the boot processor, before
/// the others start.
fn ask_balanced() {
    stela_boot_core::host_performance::INTEL_BALANCED
        .store(true, core::sync::atomic::Ordering::Relaxed);
    // SAFETY: CPL0 on the boot processor before any other processor starts;
    // nothing else writes its P-state registers.
    unsafe {
        stela_boot_core::host_performance::request_again(&mut host::pmu::PerformanceRegisters)
    };
}

/// Decide whether the cores leave part of a low package power limit to the
/// integrated GPU (`stela_boot_core::cpu_balance`), once the GPU that draws
/// is chosen and before the other processors ask for their speed.
fn balance_processors(options: &Options) {
    use core::sync::atomic::Ordering::Relaxed;
    let facts = stela_boot_core::cpu_balance::Facts {
        pm_profile: u8::try_from(PM_PROFILE.load(Relaxed)).ok(),
        budget: Some(PACKAGE_BUDGET.load(Relaxed)).filter(|&budget| budget != 0),
        integrated_i915: super::gpu::INTEGRATED_I915_DRAWS.load(Relaxed),
    };
    let decision = stela_boot_core::cpu_balance::decide(options, facts);
    output::arguments(format_args!("{}", decision.line()));
    if stela_boot_core::host_performance::asks_by_hwp()
        && stela_boot_core::cpu_balance::watches(options, facts)
    {
        stela_boot_core::cpu_balance::WATCHING.store(true, Relaxed);
        output::arguments(format_args!("{}", stela_boot_core::cpu_balance::WATCH_LINE));
    }
    if decision.on() && !stela_boot_core::host_performance::INTEL_BALANCED.load(Relaxed) {
        ask_balanced();
    }
}

/// Start the other host processors over the guest's RAM, and run the
/// bounded diagnostics that stop on them.
fn start_processors(boot: Boot<'_>, host: &mut OpenedHost) -> Processors {
    let Boot {
        handoff,
        options,
        native_processors,
    } = boot;
    let OpenedHost {
        tsc_base: native_tsc_base,
        ram: ref worker_ram,
        ..
    } = *host;
    balance_processors(options);
    crate::status::begin("Starting the other host processors");
    // The boot processor no longer runs alone; its counter keeps watching
    // its own work until the machine starts (`step_watchdog::retire`).
    super::step_watchdog::others_started();
    // SAFETY: the physical inventory and loader-owned reservations
    // were validated before any SIPI; the BSP Host is installed, guest entry
    // is excluded, and APs remain parked until canonical worker publication.
    let mut executors = unsafe {
        crate::native_smp::executor::start(
            handoff,
            native_processors.expect("validated native roster"),
            worker_ram,
            native_tsc_base,
            options.native_bootstrap_check,
        )
    }
    .unwrap_or_else(|error| {
        output::fatal(format_args!("owned native AP bootstrap refused: {error:?}"))
    });
    match executors.failure() {
        Some(failure) => {
            output::arguments(format_args!("NATIVE AP startup failed: {failure:?}\n"));
            if options.native_bootstrap_check || options.native_shared_check {
                output::fatal(format_args!(
                    "owned native AP bootstrap refused: {failure:?}"
                ));
            }
            crate::status::warn(&alloc::format!(
                "{} of {} cores started; macOS runs on {}",
                executors.started(),
                handoff.native_resources.cores,
                executors.started(),
            ));
        }
        None => crate::status::done(""),
    }
    // `--host-core on`: the reservation's last processor runs no PE. Unless
    // every reserved processor started, they all run PEs, as without it.
    if handoff.native_resources.host_core == 1 {
        let reserved = handoff.native_resources.cores as usize;
        match executors.set_aside_host_core(reserved) {
            Ok(()) => {
                let host_core = executors.host_core().expect("set aside");
                output::arguments(format_args!(
                    "HOST CORE set aside: slot={} apic={:#x}; {} PEs on the others\n",
                    host_core.slot(),
                    host_core.apic_id(),
                    executors.started(),
                ));
            }
            Err(why) => output::arguments(format_args!(
                "HOST CORE off: {why}; {} PEs, as without --host-core\n",
                executors.started(),
            )),
        }
    }
    let sender = crate::apic::Apic::new(
        handoff.apic_base,
        layout::physical(handoff.apic_base & crate::apic::BASE_ADDRESS),
    );
    #[cfg(feature = "diagnostics")]
    if options.native_bootstrap_check || options.native_shared_check {
        check_processors(boot, host, &executors, &sender);
    }
    Processors { executors, sender }
}

/// Load the guest's image, model its board and assign its PEs to the host's
/// processors, place the board's devices over its RAM, publish its topology
/// and run it until it stops. The assigned topology borrows the loaded
/// source and the roster for the whole run.
/// Writes what the boot learned of the PC (`crate::host_inventory`) into each
/// of the `gates` StelaGPU gate nodes' `stela-host` property, which the kext
/// publishes as `StelaHost`, with the translator's target and identity and
/// each GPU's VRAM.
#[cfg(feature = "nvk")]
fn describe_host(
    tree: &mut stela_loader::apple_device_tree::DeviceTree,
    gates: usize,
    target: TargetCpu,
) {
    use crate::host_inventory::{entries, number, text};
    text("TranslatorTarget", target.id());
    let id = stela_engine::translations::translator_id();
    text(
        "TranslatorID",
        id.0[..8]
            .iter()
            .map(|byte| alloc::format!("{byte:02x}"))
            .collect::<alloc::string::String>(),
    );
    for index in 0..gates {
        if let Some(bytes) = gpu::client::vram_bytes(index as u32) {
            number(alloc::format!("GPU{index}VRAMBytes"), bytes);
        }
    }
    let record = match stela_loader::stela_gpu::encode_host(&entries()) {
        Ok(record) => record,
        Err(error) => {
            crate::status::warn(&alloc::format!(
                "The PC's description has no place: {error}"
            ));
            return;
        }
    };
    for index in 0..gates {
        if let Err(error) = stela_loader::stela_gpu::set_host(tree, index, record.clone()) {
            crate::status::warn(&alloc::format!(
                "GPU {index}'s PC description has no place: {error}"
            ));
        }
    }
    output::arguments(format_args!(
        "HOST INVENTORY entries={} bytes={}\n",
        entries().len(),
        record.len()
    ));
}

/// A part of "Setting up the Mac's hardware" begins: named on the log and,
/// where a bound GPU's driver may hang the parts that wait on it
/// ([`gpu::bound_gpu_may_hang`]), stored on the USB first. The step stores
/// the log only at its end, so a part that never returns showed no line of
/// its own: this one names it. Other boots keep the step's single store,
/// whose wait each part's store would add.
fn hardware_step(name: &str) {
    output::arguments(format_args!("HARDWARE {name}\n"));
    #[cfg(feature = "nvk")]
    if gpu::bound_gpu_may_hang() {
        output::flush_log();
    }
}

fn run_guest(boot: Boot<'_>, mut host: OpenedHost, mut storage: Storage) -> ! {
    let Boot {
        handoff,
        options,
        native_processors,
    } = boot;
    let target = target(options.parallel);
    let speculation = speculation::probe(!options.no_ibpb);
    if options.no_ibpb {
        output::arguments(format_args!(
            "PREDICTION ISOLATION off (--no-ibpb): guest context switches issue no IBPB or \
             return stack refill and the guest sees no FEAT_CSV2, so its address spaces share \
             branch predictions; the CPU has the barrier: {}\n",
            speculation::enumerated()
        ));
    }
    let boot_image::GuestImage {
        entry,
        x0,
        read_only_region,
        core_locks,
        #[cfg_attr(not(feature = "nvk"), allow(unused_mut))]
        mut hidden_devices,
        live_tree: mut loaded_tree,
        source: loaded_source,
        boot_processor: bundle_boot_processor,
        hidden_clpc,
    } = boot_image::load(
        &mut host.owner.host(),
        handoff,
        options,
        host.built.as_deref(),
        storage.nvram.take(),
    );
    // The APs start before the board is modeled, so that the guest gets one
    // PE for each core that started.
    let Processors { executors, sender } = start_processors(boot, &mut host);
    let Modeled {
        mut board,
        boot_processor,
        full_profile,
        active_workers,
    } = model_board(
        boot,
        loaded_tree.as_ref(),
        bundle_boot_processor,
        target,
        speculation,
        executors.started(),
    );
    let topology_source = source_topology(
        loaded_source.as_ref(),
        loaded_tree.as_ref(),
        board.as_ref(),
        &full_profile,
        active_workers,
    );
    if loaded_tree.is_some() {
        crate::status::done("");
    }
    output::arguments(format_args!(
        "NATIVE ACTIVE workers={active_workers} parked=0 source_PEs={}\n",
        full_profile.processors.len().max(1),
    ));
    output::arguments(format_args!(
        "{}{}",
        stela_boot_core::host_performance::summary(),
        super::speed::lines()
    ));
    if loaded_tree.is_some() {
        crate::status::begin("Setting up the Mac's hardware");
    }
    hardware_step("roster");
    let roster = topology::AssignedRoster::new(
        native_processors.expect("validated native roster"),
        &executors,
        &host.owner,
    )
    .unwrap_or_else(|error| output::fatal(&error));
    let OpenedHost {
        owner: mut host_owner,
        apic_hz,
        acpi: host_acpi,
        devices:
            HostDevices {
                mut host_input,
                host_usb,
                host_bluetooth,
                host_network,
                usb_disks,
                guest_network,
                host_disks,
                fdr: mut fdr_device,
                hosted_reims,
                ..
            },
        ram: worker_ram,
        mut built,
        ..
    } = host;
    let Storage {
        backing,
        source,
        mut host_nor,
        nor_image,
        sep_state,
        board_flash,
        ..
    } = storage;
    let mut bare = host_owner.host();
    hardware_step("assign");
    let mut assigned = assign(boot, &roster, topology_source.as_ref(), &full_profile);
    #[cfg(feature = "nvk")]
    hardware_step("gpu-gates");
    #[cfg(feature = "nvk")]
    let gpu_gates = assigned
        .as_mut()
        .map(|assigned| gpu::gate::place(&mut assigned.tree))
        .unwrap_or_default();
    #[cfg(feature = "nvk")]
    let metal_device = !gpu_gates.is_empty() || hosted_reims.is_some();
    #[cfg(not(feature = "nvk"))]
    let metal_device = hosted_reims.is_some();
    if let Some(assigned) = &mut assigned
        && options.hides_agx(metal_device)
    {
        hidden_devices.extend(stela_loader::devices::hide_agx(&mut assigned.tree));
        if !metal_device {
            output::arguments(format_args!(
                "GPU none: this {} boot gives macOS no Metal device; the AGX model, which runs \
                 no GPU work, is hidden from it\n",
                if options.recovery.is_some() {
                    "recoveryOS"
                } else if options.bundle_repair {
                    "Metal plugin repair"
                } else if options.single_user {
                    "single-user"
                } else {
                    "macOS"
                }
            ));
        }
    }
    // macOS's own Wi-Fi hardware: on by default where the guest network's
    // host adapter is a Wi-Fi chip, off elsewhere, as the options say
    // (`stela_boot_core::wifi_native`), and off by default after an earlier
    // boot's macOS panicked in its drivers (`wifi_native::panic_record`).
    // The board below then places the root complex (`stela_soc::apcie`).
    // Set in the boot's own tree like the sleep refusal below.
    let wifi_native = stela_boot_core::wifi_native::choose(
        wifi_native_asked(options),
        guest_network
            .as_ref()
            .filter(|network| !network.absent())
            .map(network::GuestNetwork::wireless),
        handoff.wifi_native_earlier,
    );
    if let Some(line) = wifi_native.line() {
        output::arguments(format_args!("{line}"));
    }
    if let Some(line) = wifi_native.record_line() {
        output::arguments(format_args!("{line}"));
    }
    if let Some(assigned) = &mut assigned
        && let Some(stage) = native_wifi_stage(wifi_native)
    {
        // Checked against the board built below and the placement of its
        // root complex: a path the Mac's hardware refuses falls back to the
        // USB Ethernet bridge instead of stopping.
        match stela_loader::devices::admit_native_wifi_checked(
            &mut assigned.tree,
            stage,
            &mut hidden_devices,
            |tree, hidden| {
                stela_loader::devices::board_accepts_placing(tree, hidden, |board| {
                    mount::pcie_placement(board).map_err(|error| error.to_string())
                })
            },
        ) {
            Ok(notes) => {
                super::native_wifi_presented();
                // macOS's Wi-Fi interface has an address made from the host
                // station's, which the USB Ethernet adapter keeps.
                if let Some(network) = &guest_network {
                    stela_loader::devices::set_wifi_address(&mut assigned.tree, network.mac().0);
                }
                output::arguments(format_args!(
                    "WIFI NATIVE {stage:?}: Apple's PCIe root complex and its port 0 are \
                     presented ({} DeviceTree changes)\n",
                    notes.len()
                ));
                for note in notes {
                    output::arguments(format_args!("WIFI NATIVE dt {note}\n"));
                }
            }
            Err(reason) => output::arguments(format_args!(
                "WIFI NATIVE off: {reason}; macOS's network is the USB Ethernet bridge, as with \
                 --no-wifi-native\n"
            )),
        }
    }
    // Set in the boot's own tree, not the bundle's, so no bundle revision
    // changes and a bundle already on a stick takes it too.
    if let Some(assigned) = &mut assigned {
        output::arguments(format_args!(
            "{}",
            stela_loader::devices::sleep_line(stela_loader::devices::disable_system_sleep(
                &mut assigned.tree
            ))
        ));
    }
    #[cfg(feature = "hosted-reims-graphics")]
    if let Some(assigned) = &mut assigned
        && hosted_reims.is_some()
    {
        let retired = stela_loader::devices::hide_external_outputs(&mut assigned.tree);
        if !retired.is_empty() {
            output::arguments(format_args!(
                "GUEST Reims hides DCP external outputs ({} nodes) so ReimsGraphics is the sole display\n",
                retired.len()
            ));
            hidden_devices.extend(retired);
        }
    }
    hardware_step("canonical-ram");
    // SAFETY: all raw guest input copies have ended, AP executors are waiting
    // for their guest contexts, and no guest/device DMA producer has entered.
    // The same loader bytes are for every subsequent native CPU and synchronous device writer.
    let canonical_ram = unsafe {
        crate::native_smp::canonical::reserve_for_workers(
            handoff,
            &worker_ram,
            native_processors.expect("validated native roster"),
            &executors,
        )
    }
    .unwrap_or_else(|error| output::fatal(error));
    // The translator compiles for the canonical RAM's target (the BSP's live
    // features under the common worker ceiling), not the board profile's
    // ID-register list in `target`.
    #[cfg(feature = "nvk")]
    if let Some(assigned) = &mut assigned {
        hardware_step("describe-host");
        describe_host(&mut assigned.tree, gpu_gates.len(), canonical_ram.target());
    }
    hardware_step("board");
    if let Some(assigned) = &assigned {
        board = Some(assigned_board(
            handoff,
            assigned,
            &full_profile,
            boot_processor,
        ));
    }
    let direct_reims_region =
        handoff.hosted_reims_region.bytes == stela_contracts::reims_hosted::REGION_BYTES;
    let reims = hosted_reims.as_ref().map(|_| {
        let (apertures, vector) = hosted_reims_placement(
            options,
            &worker_ram,
            direct_reims_region.then_some(handoff.hosted_reims_region.physical),
            board.as_ref(),
            assigned.as_ref().map(|assigned| &assigned.tree),
        );
        if let (Some(assigned), Some(vector)) = (&mut assigned, vector) {
            stela_loader::stela_gpu::place_hosted_reims(&mut assigned.tree, apertures, vector)
                .unwrap_or_else(|error| output::fatal(error));
            output::arguments(format_args!(
                "GUEST Reims DeviceTree /arm-io/reims-graphics irq={vector}\n"
            ));
        }
        (apertures, vector)
    });
    let projected_bytes = assigned.as_ref().map(|assigned| assigned.tree.serialize());
    if reims.is_some_and(|(_, vector)| vector.is_some())
        && let (Some(previous), Some(bytes)) = (&board, &projected_bytes)
    {
        let described = board::board(bytes).unwrap_or_else(|error| output::fatal(error));
        if described.aic != previous.aic {
            output::fatal("Reims DeviceTree changed the board's AIC capacity");
        }
        board = Some(described);
    }
    // The verified image is placed and its provenance is owned. The
    // remaining device and flash consumers read board firmware by name.
    if let Some(files) = &mut built {
        let firmware = board
            .as_ref()
            .map(board::Board::firmware_files)
            .unwrap_or_default();
        files.retain(|(name, _)| firmware.contains(name));
    }
    let tree = projected_bytes
        .as_deref()
        .or_else(|| loaded_tree.as_ref().map(|tree| tree.bytes()));
    let boot_processor = board
        .as_ref()
        .and_then(|board| board.boot_processor.as_ref())
        .map_or(0, |boot| boot.cpu);
    mount::clpc_absence(&hidden_clpc, &mut |arguments| output::arguments(arguments));
    admit_board(&mut board, tree, &hidden_devices, nor_image);
    let profile = assigned
        .as_ref()
        .map_or_else(|| full_profile.clone(), |assigned| assigned.profile.clone());
    // The real kernelcache starts SPTM at EL2: it writes TPIDR_EL2 and keeps
    // its per-CPU pointer in TPIDR_GL2. HCR_EL2.E2H is RES1 on this profile
    // (SPTM installs its vectors through VBAR_EL1 before it ORs TGE and E2H
    // into HCR_EL2, which reaches VBAR_EL2 only with E2H already set); the
    // other HCR_EL2 bits reset to 0. Every other image starts there too:
    // the canonical memory owner admits MMU-off execution at EL2 alone,
    // and Stela's test kernel makes itself a
    // VHE host as XNU does.
    let el = 2;
    output::arguments(format_args!(
        "ENTRY pc={entry:#x} x0={x0:#x} el={el} mmu=off profile={} target={} apic_hz={apic_hz} \
         prediction_isolation={} faulting_data_barrier={}\n",
        profile.name,
        canonical_ram.target().id(),
        speculation.contexts,
        speculation.faulting_data,
    ));
    let mut cpu = Cpu::of(profile.chip, entry, Pstate::reset(el));
    cpu.state.x[0] = x0;
    let now = stela_engine::machine::Host::counter(&mut bare);
    hardware_step("place-devices");
    let lent_bluetooth = host_bluetooth
        .as_ref()
        .and_then(bluetooth::HostBluetooth::lent_address);
    let last_bluetooth = match host_nor.as_mut() {
        Some(nor) => nor.bluetooth_address(lent_bluetooth),
        None => lent_bluetooth,
    };
    let Placed {
        mut devices,
        restore_usb,
        cacheless_memory,
    } = place_devices(
        boot,
        Placement {
            built: built.as_deref(),
            entry,
            now,
            read_only_region,
            backing,
            sep_state,
            board_flash,
            rtc_anchor: host_nor.as_ref().and_then(nor::HostNor::loaded_anchor),
            usb_disks,
            guest_mac: guest_network.as_ref().map(network::GuestNetwork::mac),
            guest_bluetooth: host_bluetooth
                .as_ref()
                .map(|bluetooth| bluetooth.kind(last_bluetooth)),
            // As the disk-port count below reads it: only with host input.
            guest_trackpad: options
                .guest_trackpad()
                .and_then(|kind| Some(host_input.as_mut()?.trackpad(kind))),
        },
        board.as_ref(),
        &core_locks,
        &canonical_ram,
        loaded_source.as_ref(),
        tree,
    );
    if let Some((mut transport, (apertures, vector))) = hosted_reims.zip(reims) {
        let fixed_reims_host = direct_reims_region.then_some(handoff.hosted_reims_region.physical);
        let dram_ranges: alloc::vec::Vec<(u64, u64, u64)> = worker_ram
            .iter()
            .filter(|range| Some(range.host) != fixed_reims_host)
            .map(|range| (range.guest, range.host, range.bytes))
            .collect();
        match transport.publish_guest_ram(&dram_ranges) {
            Ok(Some(committed)) => output::arguments(format_args!(
                "GUEST Reims zero-copy RAM map ranges={committed} (staged={})\n",
                dram_ranges.len()
            )),
            Ok(None) => output::arguments(format_args!(
                "GUEST Reims zero-copy RAM map unsupported by host QEMU (copy-only mode)\n"
            )),
            Err(error) => output::arguments(format_args!(
                "GUEST Reims zero-copy RAM map warning: {error}\n"
            )),
        }
        let installed = match (direct_reims_region, vector) {
            (true, Some(vector)) => {
                devices.add_hosted_reims_direct_region_with_interrupt(apertures, transport, vector)
            }
            (true, None) => devices.add_hosted_reims_direct_region(apertures, transport),
            (false, Some(vector)) => {
                devices.add_hosted_reims_with_interrupt(apertures, transport, vector)
            }
            (false, None) => devices.add_hosted_reims(apertures, transport),
        };
        installed
            .unwrap_or_else(|error| output::fatal(format_args!("hosted Reims guest bus: {error:?}")));
        output::arguments(format_args!(
            "GUEST Reims MMIO registers={:#x} region={:#x} doorbells={:#x}\n",
            apertures.registers, apertures.region, apertures.doorbells
        ));
        if direct_reims_region {
            output::arguments(format_args!(
                "GUEST Reims region direct-mapped RAM pa={:#x} host={:#x}\n",
                apertures.region, handoff.hosted_reims_region.physical
            ));
        }
        if let Some(vector) = vector {
            output::arguments(format_args!("GUEST Reims AIC vector={vector}\n"));
        }
    }
    #[cfg(feature = "nvk")]
    hardware_step("add-gpu-gates");
    #[cfg(feature = "nvk")]
    if let Some(board) = &board {
        for (placement, service) in gpu_gates {
            // The board's AIC took its dies and inputs from this vector too.
            let per_die = u32::from(board.aic.layout.max_irq());
            let irq = stela_contracts::interrupt::AicInput::new(
                (placement.irq / per_die) as u8,
                (placement.irq % per_die) as u16,
            );
            devices
                .add_gpu_gate(placement.physical, irq, service)
                .unwrap_or_else(|error| output::fatal(&error));
        }
    }
    // Device placement has copied the carried firmware. This function
    // never returns, so release the remaining input buffers here.
    drop(built);
    hardware_step("processor-power");
    let processor_power = connect_processor_power(
        &mut devices,
        topology_source.as_ref(),
        assigned.as_ref(),
        loaded_source.as_ref(),
        &full_profile,
    );
    let worker_bindings = worker_bindings(assigned.as_ref());
    if tree.is_some() {
        // The CPU profile's name is for the log, not the screen.
        output::arguments(format_args!("BOOT CPU profile {}\n", profile.name));
        crate::status::done("");
    }
    let restore = source.map(|source| {
        prepare_restore(
            boot,
            source,
            restore_usb.unwrap(),
            tree,
            &host_network,
            fdr_device.take(),
        )
    });
    // All source/resource preparation precedes the first publication.
    // A reached write failure is terminal before any guest entry.
    let _published_tree = assigned.as_ref().map(|assigned| {
        publish_assigned(
            assigned,
            loaded_tree.take().expect("retained source tree"),
            &canonical_ram,
            cacheless_memory,
            projected_bytes.as_deref(),
        )
    });
    let boot_progress = boot_progress(loaded_source.as_ref());
    drop(assigned);
    drop(roster);
    start_machine(
        boot,
        MachineParts {
            owner: host_owner,
            executors,
            sender,
            ram: canonical_ram,
            cpu,
            devices,
            profile,
            boot_processor,
            worker_bindings,
            processor_power,
            core_locks,
            _published: _published_tree,
            io: RunIo {
                restore,
                host_input,
                host_usb,
                host_bluetooth,
                guest_network,
                host_nor,
                host_disks,
                host_acpi,
                boot_progress,
            },
        },
    )
}

/// The guest's board as its live DeviceTree describes it, its boot PE and
/// CPU profile, and how many host processors run its PEs.
struct Modeled {
    board: Option<board::Board>,
    boot_processor: usize,
    full_profile: CpuProfile,
    active_workers: usize,
}

/// Model the board of the loaded DeviceTree, whose boot PE must be the one
/// the verified bundle hands off to, for the `started` host processors.
fn model_board(
    boot: Boot<'_>,
    loaded_tree: Option<&bundle::live_tree::LiveTree>,
    bundle_boot_processor: Option<usize>,
    target: TargetCpu,
    speculation: Speculation,
    started: usize,
) -> Modeled {
    let source_tree = loaded_tree.as_ref().map(|tree| tree.bytes());
    if source_tree.is_some() {
        crate::status::begin("Checking the Mac's CPU topology");
    }
    let board = source_tree.map(|tree| {
        board::board(tree).unwrap_or_else(|error| {
            output::fatal(format_args!("the board could not be modeled: {error}"))
        })
    });
    let boot_processor = match board.as_ref() {
        Some(board) => {
            let boot = board
                .boot_processor
                .as_ref()
                .unwrap_or_else(|| output::fatal("the DeviceTree has no running boot PE"));
            if bundle_boot_processor != Some(boot.cpu) {
                output::fatal("the board boot PE differs from the verified bundle handoff");
            }
            output::arguments(format_args!(
                "BOOT PE index={} path={} affinity={:#x} cluster={}\n",
                boot.cpu,
                boot.path,
                boot.affinity,
                char::from(boot.cluster_type),
            ));
            boot.cpu
        }
        None => {
            if bundle_boot_processor.is_some() {
                output::fatal("a selected boot PE requires a live DeviceTree");
            }
            0
        }
    };
    let full_profile = match &board {
        Some(board) => board_profile(board, target, speculation),
        None => test_profile(target, speculation),
    };
    let active_workers = started;
    let source_pes = full_profile.processors.len().max(1);
    let available = boot
        .native_processors
        .expect("validated native roster")
        .logical_count as usize;
    boot.options
        .validate_native_cores(available, active_workers, source_pes)
        .unwrap_or_else(|error| output::fatal(&error));
    Modeled {
        board,
        boot_processor,
        full_profile,
        active_workers,
    }
}

/// Connect the assigned PEs' power to the PMGR resources of the source
/// board they were assigned from.
fn connect_processor_power(
    devices: &mut AppleDevices,
    topology_source: Option<&topology::Source<'_>>,
    assigned: Option<&topology::Prepared<'_>>,
    loaded_source: Option<&bundle::source::Intake>,
    full_profile: &CpuProfile,
) -> Vec<stela_engine::machine::engine::ProcessorBinding> {
    match (topology_source, assigned, loaded_source) {
        (Some(source), Some(assigned), Some(intake)) => {
            let original = stela_contracts::adt::Node::root(intake.original())
                .unwrap_or_else(|| output::fatal("retained original source ADT is malformed"));
            devices
                .connect_processor_power(
                    source.resources.graph(),
                    &original,
                    full_profile,
                    &assigned.plan,
                    source.acc_harvesting(),
                )
                .unwrap_or_else(|error| output::fatal(&error))
        }
        (None, None, None) => Vec::new(),
        _ => output::fatal("assigned processor power lost its retained source owner"),
    }
}

/// Which host worker runs each PE: the assignment's, else the boot
/// processor runs PE 0.
fn worker_bindings(
    assigned: Option<&topology::Prepared<'_>>,
) -> Vec<stela_engine::machine::engine::publication::WorkerBinding> {
    match assigned {
        Some(assigned) => assigned
            .worker_bindings()
            .unwrap_or_else(|error| output::fatal(&error)),
        None => alloc::vec![stela_engine::machine::engine::publication::WorkerBinding {
            pe: 0,
            worker: stela_engine::machine::engine::publication::WorkerId(0),
        }],
    }
}

/// What the machine is made from once the guest's topology is published.
struct MachineParts {
    owner: host::HostOwner,
    executors: crate::native_smp::executor::Executors,
    sender: crate::apic::Apic,
    ram: alloc::sync::Arc<stela_engine::memory::RegisteredSystemRam>,
    cpu: Cpu,
    devices: AppleDevices,
    profile: CpuProfile,
    boot_processor: usize,
    worker_bindings: Vec<stela_engine::machine::engine::publication::WorkerBinding>,
    processor_power: Vec<stela_engine::machine::engine::ProcessorBinding>,
    core_locks: stela_engine::machine::ctrr::CoreLocks,
    /// The published DeviceTree, kept for the whole run.
    _published: Option<bundle::live_tree::LiveTree>,
    io: RunIo,
}

/// Make the machine on the host's processors, in parallel when asked, and
/// run it until it stops.
fn start_machine(boot: Boot<'_>, parts: MachineParts) -> ! {
    let Boot {
        handoff,
        options,
        native_processors,
    } = boot;
    let MachineParts {
        owner: mut host_owner,
        executors,
        sender,
        ram: canonical_ram,
        cpu,
        devices,
        profile,
        boot_processor,
        worker_bindings,
        processor_power,
        core_locks,
        _published,
        io,
    } = parts;
    // The boot processor's counter is free for `--profile` from here on,
    // and the other processors watch its steps once they run the guest.
    // Until here it watched what the boot processor did alone before the
    // guest: the install image's reads (`prepare_restore`), where nothing
    // looked at a wait that never returned.
    super::step_watchdog::retire();
    let capture = native_processors.expect("validated native roster");
    let hub = stela_engine::machine::engine::Hub::new(
        profile.processors.len().max(1),
        parallel::Doorbells::new(profile.processors.len().max(1), &worker_bindings, |slot| {
            let selected = *capture.selected.get(slot)? as usize;
            u32::try_from(capture.processors.get(selected)?.apic_id).ok()
        }),
    );
    // Profile observations copy only the owners' last materialized images;
    // they are stale diagnostics, not coherent source-state receipts.
    hub.set_source_observations(options.profile);
    gpu::set_hub(hub.clone(), boot_processor);
    // The guest network's receive signal goes, once the guest's link is up,
    // to the last PE's core: macOS runs the lower PEs first and leaves the
    // last one mostly waiting, so it takes the interrupt at once, where the
    // boot PE takes it only between its slices.
    if let Some(binding) = worker_bindings.iter().max_by_key(|binding| binding.pe)
        && let Some(&selected) = capture.selected.get(binding.worker.0)
        && let Some(processor) = capture.processors.get(selected as usize)
        && binding.worker.0 != 0
    {
        network::set_receive_core(processor.apic_id);
    }
    let devices = parallel::Board::new(devices, hub.clone());
    let settings = parallel::Settings {
        traces: options.traces.clone(),
        watches: options.watches.clone(),
        step_timing: options.profile,
        amx_model: options.amx_model().0,
        tlbi_keep: options.tlbi_keep(),
        share_aliases: options.share_aliases(),
        refill_cap: options.refill_cap(),
        hle: stela_engine::hle::Config::boot(options.hle, &options.hle_off),
        tier2: super::tier2_options(options),
    };
    // The loader handle's last RAM copy preceded canonical registration; its
    // borrow has ended. It never executes a guest instruction.
    // SAFETY: started executors, kept source Plan/profile and exact
    // RAM/device owners remain live for the whole non-returning run below.
    let mut machine = unsafe {
        crate::native_smp::canonical::prepare_with_locks(
            crate::native_smp::canonical::Preparation {
                handoff,
                capture: native_processors.expect("validated native roster"),
                executors: &executors,
                sender: &sender,
                owner: &mut host_owner,
                ram: canonical_ram,
                cpu,
                devices,
                profile,
                boot_processor,
                assignments: &worker_bindings,
                processor_power: &processor_power,
            },
            options.native_artifacts,
            Some(core_locks),
        )
    }
    .unwrap_or_else(|error| output::fatal(error));
    if options.parallel {
        // The workers are held for good, and their cores run PEs instead.
        // SAFETY: as for `run_serialized` below.
        if let Err(stop) = unsafe { machine.hold_serialized() } {
            output::fatal(format_args!(
                "the serial workers could not be held: {stop:?}"
            ));
        }
        machine
            .enter_parallel(hub)
            .unwrap_or_else(|error| output::fatal(error));
        output::arguments(format_args!(
            "PARALLEL home count={}\n",
            if machine.count_reads_natively() {
                "native"
            } else {
                "still"
            }
        ));
        translations::share(handoff.kept_code as usize);
        parallel::spawn(
            &machine,
            &worker_bindings,
            &executors,
            &sender,
            handoff.tsc_hz,
            &settings,
        )
        .unwrap_or_else(|error| output::fatal(error));
        // `--host-core on`: its loop, and the ping it must answer before
        // the guest starts, else PE 0 keeps everything.
        host_core::start(&executors, &sender, handoff.tsc_hz, worker_bindings.len());
    }
    // The run's driver calls keep the engine's TLB entries; the serialized
    // workers' validations require PCIDE clear.
    let _tagged = options
        .parallel
        .then(storage::TaggedRoots::enable)
        .flatten();
    run_machine(machine, options, handoff, io, |machine, limit| {
        // SAFETY: the same fixed workers and canonical producer set stay
        // kept; an unsupported native service returns without fallback.
        unsafe {
            if options.native_rounds {
                crate::native_smp::canonical::run_slice_for(
                    machine,
                    limit,
                    handoff.tsc_hz / WAIT_POLLS_PER_SECOND,
                )
            } else {
                machine.run_serialized_with_budget(parallel::RunBudget {
                    blocks: limit,
                    host_ticks: Some(gpu::slice(host::COUNTER_HZ / HOME_SLICES_PER_SECOND)),
                })
            }
        }
    })
}

/// What probe found of the GPUs and the platform around them: the display
/// controllers, the chipset functions, each GPU's ACPI companion and the
/// ports above each GPU.
type FoundGpus = (
    Vec<stela_drivers::gpu::Adapter>,
    Vec<stela_drivers::probe::ChipsetFunction>,
    Vec<(stela_drivers::bus::pci::Address, String)>,
    stela_drivers::probe::GpuPorts,
);

/// Claim the GPUs from probe and start them in the host's Linux environment.
/// A GPU that cannot start is reported, and the Mac boots without it; where a
/// GPU chosen to draw does not start, the GPUs that draw in its place are
/// claimed and started ([`gpu::Fallback`]). When any started, the answer
/// claims more should a Metal device not open on them.
fn open_gpus(
    work: &'static kernel_work::KernelWork,
    mmio: Option<&'static crate::native_mmio::Source>,
    remappers: &'static remapping::Remappers,
    acpi: Option<&'static aml::HostAcpi>,
    handoff: &Handoff,
    firmware: &Option<alloc::sync::Arc<stela_drivers::firmware::Catalog>>,
    (adapters, chipset, companions, ports): FoundGpus,
) -> Option<gpu::Fallback> {
    let heap = handoff.heap.physical..handoff.heap.physical + handoff.heap.bytes;
    let guest_ram: Vec<_> = handoff.guest[..handoff.guest_count]
        .iter()
        .map(|region| region.physical..region.physical + region.bytes)
        .collect();
    let Some(window) = mmio.and_then(|mmio| mmio.window()) else {
        crate::status::warn("this PC cannot map a GPU's memory, so it is left unused");
        return None;
    };
    let mmio = mmio?;
    if let Err(error) = work.service_clock().and_then(|clock| clock.epoch()) {
        crate::status::warn(&stela_boot_core::work_status::gpu_without_clock(
            crate::cpu::INVARIANT_TSC.present(),
            &format!("{error}"),
        ));
        return None;
    }
    let tsc_hz = handoff.tsc_hz;
    #[cfg(feature = "nvk")]
    let heap_bytes = heap.end - heap.start;
    crate::status::begin(stela_boot_core::gpu_step::TITLE);
    let gop = if handoff.screen.is_some() {
        mmio.verified_framebuffer()
    } else {
        Ok(crate::pci_io::ScreenOwner::NoScreen)
    };
    let firmware = firmware.clone();
    // Named on the screen when no GPU starts; the claim takes `adapters`.
    let found = adapters.clone();
    // GSP-RM takes the GPU's ACPI data at its start: it is read first, in a
    // bounded firmware call.
    #[cfg(feature = "nvk")]
    if let Some(acpi) = acpi {
        let (adapters, companions) = (adapters.clone(), companions.clone());
        acpi.firmware(
            "GPU ACPI data",
            "GSP-RM gets none of it",
            false,
            move |session| gpu::acpi_backlight::load(session, &adapters, &companions),
        );
    }
    let claiming = host::rdtsc();
    // What a claim reads beyond the adapter, for the start's claims and a
    // fallback's.
    let inputs = alloc::rc::Rc::new((chipset, ports, firmware));
    // The firmware's memory is read through the ACPI owner: a GPU's
    // configuration may point at a table there.
    let services = {
        let (heap, guest_ram) = (heap.clone(), guest_ram.clone());
        move || {
            services::Services::new(mmio, remappers, acpi, heap.clone(), tsc_hz, Vec::new())
                .with_guest_ram(guest_ram.clone())
        }
    };
    let claimed = work.call_owned(60_000_000, {
        let (inputs, services) = (inputs.clone(), services.clone());
        move || {
            let services = services();
            let random = stela_drivers::probe::NativeServices::entropy(&services)
                .ok()
                .and_then(|entropy| stela_linux::random::Seeded::from_entropy(&*entropy).ok());
            let (chipset, ports, firmware) = &*inputs;
            let (claimed, refused, census) = match random {
                Some(_) => gpu::claim_all(
                    &services,
                    &adapters,
                    gop,
                    &gpu::ClaimInputs {
                        chipset,
                        ports,
                        catalog: firmware.as_ref(),
                        port_above: &|address| gpu::link::port_above(mmio, address),
                    },
                ),
                None => (Vec::new(), Vec::new(), None),
            };
            (claimed, refused, census, random)
        }
    });
    let (claimed, refused, census, random) = match claimed {
        Ok((claimed, refused, census, Some(random))) if !claimed.is_empty() => {
            (claimed, refused, census, random)
        }
        Ok((_, refused, ..)) => {
            // Each GPU that did not start, and why, or that there is none.
            let ports: Vec<_> = stela_drivers::gpu::stack::STACKS
                .iter()
                .map(|stack| stack.vendor)
                .collect();
            show_gpu_step(stela_boot_core::gpu_step::not_started(
                &found, &refused, &ports,
            ));
            return None;
        }
        Err(error) => {
            crate::status::warn(&format!(
                "the GPU could not be claimed: {error}. This is a Stambha bug; the boot log on \
                 this USB holds the details"
            ));
            return None;
        }
    };
    let machine = gpu::Machine {
        work,
        window,
        random,
        tsc_hz,
        wall: handoff.wall,
        fallback_words: census
            .as_ref()
            .map_or_else(Vec::new, gpu::Census::fallback_words),
        #[cfg(feature = "nvk")]
        heap_bytes,
    };
    // A fallback's claims run as the start's did, in a continuation of
    // their own.
    #[cfg_attr(not(feature = "nvk"), allow(unused_mut))]
    let mut fallback = gpu::Fallback::new(
        census,
        alloc::boxed::Box::new(move |census, failed| {
            let (inputs, services) = (inputs.clone(), services.clone());
            work.call_owned(60_000_000, move || {
                let mut census = census;
                let (chipset, ports, firmware) = &*inputs;
                let (claimed, refused) = gpu::claim_fallback(
                    &services(),
                    &mut census,
                    &failed,
                    &gpu::ClaimInputs {
                        chipset,
                        ports,
                        catalog: firmware.as_ref(),
                        port_above: &|address| gpu::link::port_above(mmio, address),
                    },
                );
                (census, claimed, refused)
            })
            .ok()
        }),
    );
    gpu::amd_acpi_methods(acpi, &claimed, found.clone(), companions);
    let starting = gpu::claimed_adapters(&claimed, &found);
    // Store the claim's lines before Linux starts, so the USB keeps them
    // even when the start never returns.
    output::flush_log();
    let opening = host::rdtsc();
    // A stop inside the start stores the USB's log from there.
    let opened = storage::in_gpu_start(|| gpu::open(machine, claimed));
    // A GPU chosen to draw that no driver bound gives way to the next.
    #[cfg(feature = "nvk")]
    let opened = storage::in_gpu_start(|| gpu::fall_back_after_probe(opened, &mut fallback));
    // `GPU START claim_ms=… linux_ms=… probe_ms=… total_ms=…`: claiming the
    // functions, starting Linux, and the drivers' probe: nouveau's boots the
    // GSP and binds DRM.
    let ms = |ticks: u64| ticks / (tsc_hz / 1000).max(1);
    let (linux, probe) = gpu::start_times();
    output::arguments(format_args!(
        "GPU START claim_ms={} linux_ms={} probe_ms={} total_ms={}\n",
        ms(opening.wrapping_sub(claiming)),
        ms(linux),
        ms(probe),
        ms(host::rdtsc().wrapping_sub(claiming)),
    ));
    let ok = match opened {
        Ok(()) => {
            // The GPU that draws, then why each other GPU found does not.
            show_gpu_step(gpu::started(&refused));
            true
        }
        // Each GPU no driver bound said so as its probe ended.
        #[cfg(feature = "nvk")]
        Err(gpu::Error::NoDevices) => {
            crate::status::warn(stela_boot_core::gpu_status::NONE_BOUND);
            false
        }
        Err(error) => {
            crate::status::warn(&stela_boot_core::gpu_status::failed(
                &starting,
                &format!("{error}"),
            ));
            false
        }
    };
    // The start's last lines and its result go on the stick now, outside the
    // start, rather than at the next periodic store: a stop in what follows
    // keeps them.
    output::flush_log();
    ok.then_some(fallback)
}

/// Shows the GPU step's lines ([`stela_boot_core::gpu_step`]): the first
/// ends the step, the others are lines of their own.
fn show_gpu_step(lines: Vec<(stela_boot_core::gpu_step::Mark, String)>) {
    use stela_boot_core::gpu_step::Mark;
    let mut lines = lines.into_iter();
    match lines.next() {
        Some((Mark::Ok, text)) => crate::status::done(&text),
        Some((_, text)) => crate::status::warn(&text),
        None => crate::status::done(""),
    }
    for (mark, text) in lines {
        match mark {
            Mark::Info => crate::status::info(&text),
            Mark::Ok | Mark::Warn => crate::status::warning(&text),
        }
    }
}

/// What the board's devices are placed from besides the board itself.
struct Placement<'a> {
    built: Option<&'a [(alloc::string::String, Vec<u8>)]>,
    entry: u64,
    now: u64,
    read_only_region: Option<(u64, u64)>,
    backing: Option<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
    sep_state: Option<stela_soc::machine::sep_state::Location>,
    board_flash: Option<nor::BoardFlash>,
    rtc_anchor: Option<stela_soc::machine::RtcAnchor>,
    usb_disks: Vec<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
    guest_mac: Option<stela_drivers::net::Mac>,
    guest_bluetooth: Option<stela_soc::machine::UsbBluetooth>,
    guest_trackpad: Option<stela_soc::usb::trackpad::Config>,
}

/// The placed devices, the USB port a restore drives, and whether guest
/// memory is placed without the translation cache.
struct Placed {
    devices: AppleDevices,
    restore_usb: Option<stela_soc::machine::UsbId>,
    cacheless_memory: bool,
}

/// Place the board's devices with their firmware, scanout, clocks and
/// storage, and bind the native PMP when guest memory is cacheless.
fn place_devices(
    boot: Boot<'_>,
    placement: Placement<'_>,
    board: Option<&board::Board>,
    core_locks: &stela_engine::machine::ctrr::CoreLocks,
    canonical_ram: &alloc::sync::Arc<stela_engine::memory::RegisteredSystemRam>,
    loaded_source: Option<&bundle::source::Intake>,
    tree: Option<&[u8]>,
) -> Placed {
    let Boot {
        handoff,
        options,
        native_processors,
    } = boot;
    let Placement {
        built,
        entry,
        now,
        mut board_flash,
        ..
    } = placement;
    let reset = options.bundle.then_some(entry);
    // Board device firmware images travel in the bundle by guest file name;
    // a bundle built from an installed disk finds them in the board's flash.
    let files = &handoff.files[..handoff.file_count];
    let carried = |name: &str| -> Option<&[u8]> {
        match built {
            Some(built) => built
                .iter()
                .find(|(file, _)| file == name)
                .map(|(_, bytes)| bytes.as_slice()),
            None => files
                .iter()
                .find(|file| file.name() == name)
                .map(bundle::contents),
        }
    };
    let flash = board_flash.as_ref();
    let firmware = |name: &str| -> Option<&[u8]> {
        carried(name).or_else(|| flash.and_then(|flash| flash.image(name)))
    };
    // `copied`: a bound GPU draws the frames, with no display of its own.
    let firmware_scanout = |copied: bool| {
        handoff
            .screen
            .filter(|screen| screen.available())
            .map(|screen| {
                let screen = screen.relocated(layout::physical(screen.base as u64) as usize);
                let scanout = display::GopScanout::new(screen, options.scanout_mirror);
                let scanout = match copied {
                    true => scanout.copying_gpu_frames(),
                    false => scanout,
                };
                alloc::boxed::Box::new(scanout)
                    as alloc::boxed::Box<dyn stela_soc::machine::Scanout>
            })
    };
    // amdgpu retired the firmware's screen to claim its GPU and gave no
    // display in its place; the Mac keeps a monitor at that screen's mode.
    let headless_scanout = || {
        handoff.screen.map(|screen| {
            let (width, height) = screen.resolution();
            output::arguments(format_args!(
                "DISPLAY headless scanout {width}x{height}: the firmware's screen was retired for the GPU\n"
            ));
            alloc::boxed::Box::new(display::HeadlessScanout::new(width, height))
                as alloc::boxed::Box<dyn stela_soc::machine::Scanout>
        })
    };
    // The firmware's scanout keeps its newest frame itself; a GPU's is
    // wrapped to keep one for `--scanout-mirror`. A bound GPU with no display
    // leaves the firmware's screen on another adapter showing its frames
    // (`GopScanout::copying_gpu_frames`). With neither a GPU's display nor
    // the firmware's screen, which a bound GPU's reset ended, the guest keeps
    // that screen's mode and a GPU's display found later shows it.
    #[cfg(feature = "nvk")]
    let mirrored = |scanout: alloc::boxed::Box<dyn stela_soc::machine::Scanout>| match options
        .scanout_mirror
    {
        true => alloc::boxed::Box::new(display::MirroredScanout::new(scanout)) as _,
        false => scanout,
    };
    #[cfg(feature = "nvk")]
    hardware_step("scanout");
    #[cfg(feature = "nvk")]
    let scanout = gpu::display::scanout()
        .map(mirrored)
        .or_else(|| firmware_scanout(gpu::display::drawn_without_display()))
        .or_else(|| gpu::display::awaited(handoff.screen).map(mirrored))
        .or_else(headless_scanout);
    #[cfg(not(feature = "nvk"))]
    let scanout = firmware_scanout(false).or_else(headless_scanout);
    hardware_step("devices");
    let programmed = mount::memory_locks(placement.read_only_region, core_locks);
    let memory = board.and_then(|board| memory_resources(board, canonical_ram, programmed));
    let cacheless_memory = memory.is_some();
    let (mut devices, restore_usb) = match devices(
        board,
        mount::Inputs {
            programmed,
            reset,
            now,
            wall: handoff.wall.map(|wall| WallClock {
                // The firmware's time, carried forward to the counter's `now`.
                unix_seconds: wall.unix_seconds_at(host::rdtsc(), handoff.tsc_hz),
                counter: now,
            }),
            rtc_anchor: placement.rtc_anchor,
            backing: placement.backing,
            sep_state: placement.sep_state,
            sep_observe: options.sep_observe,
            // The install's first recoveryOS policy nonce is the one its
            // staged LocalPolicy answer binds.
            sep_recovery_policy_nonce: options
                .install
                .is_some()
                .then(|| restore::staged_answers(handoff))
                .flatten()
                .and_then(|set| set.policy_nonce),
            entropy: alloc::boxed::Box::new(bundle::entropy),
            restore: options.restore || options.install.is_some(),
            input: options.input,
            usb: stela_soc::machine::UsbCables {
                disks: placement.usb_disks,
                network: placement.guest_mac,
                bluetooth: placement.guest_bluetooth,
                system_control: options.lid_sleep,
                trackpad: placement.guest_trackpad,
                audio: options.audio,
            },
            scanout,
            firmware: &firmware,
            build: loaded_source.map(|source| {
                stela_formats::builds::find(&source.selected().product_build)
                    .unwrap_or_else(|error| output::fatal(error))
            }),
        },
        memory,
    ) {
        Ok(devices) => devices,
        Err(error) => output::fatal(format_args!(
            "the board devices could not be placed: {error}"
        )),
    };
    if let (Some(flash), Some(board)) = (&mut board_flash, board) {
        let images: Vec<_> = board
            .firmware_files()
            .into_iter()
            .filter_map(|name| {
                let bytes = carried(&name)?;
                Some((name, bytes))
            })
            .collect();
        flash.keep(&images);
    }
    if cacheless_memory
        && let (Some(board), Some(intake), Some(tree)) = (board, loaded_source, tree)
    {
        bind_native_pmp(
            &mut devices,
            board,
            intake,
            tree,
            native_processors,
            canonical_ram,
        );
    }
    Placed {
        devices,
        restore_usb,
        cacheless_memory,
    }
}

/// Publish the assigned topology over the loaded DeviceTree in guest
/// memory. A write failure is terminal before any guest entry.
fn publish_assigned(
    assigned: &topology::Prepared<'_>,
    live: bundle::live_tree::LiveTree,
    canonical_ram: &alloc::sync::Arc<stela_engine::memory::RegisteredSystemRam>,
    cacheless_memory: bool,
    projected: Option<&[u8]>,
) -> bundle::live_tree::LiveTree {
    // SAFETY: cold owner, parked APs, no frame loans or device DMA;
    // every earlier raw guest copy has completed.
    let mut memory = unsafe { bundle::live_tree::registered::ColdRam::new(canonical_ram) };
    let published = if cacheless_memory {
        live.publish_cacheless(&mut memory, &assigned.tree)
    } else {
        live.publish(&mut memory, &assigned.tree)
    }
    .unwrap_or_else(|error| output::fatal(&error));
    if Some(published.bytes()) != projected {
        output::fatal("published assigned topology differs from the prepared device graph");
    }
    published
}

/// Track boot progress through the source manifest's regions.
fn boot_progress(loaded_source: Option<&bundle::source::Intake>) -> progress::BootProgress {
    loaded_source.map_or_else(progress::BootProgress::default, |source| {
        progress::BootProgress::new(
            source
                .manifest()
                .regions
                .iter()
                .map(|region| (region.name.as_str(), region.guest_pa, region.memory_bytes)),
        )
    })
}

/// Assign the source board's projected PEs to the entire started roster.
fn assign<'s>(
    boot: Boot<'_>,
    roster: &'s topology::AssignedRoster<'_>,
    topology_source: Option<&'s topology::Source<'_>>,
    full_profile: &CpuProfile,
) -> Option<topology::Prepared<'s>> {
    let Boot {
        options,
        native_processors,
        ..
    } = boot;
    let mut assigned = topology_source.map(|source| {
        source
            .prepare_on(
                roster,
                full_profile.clone(),
                native_processors.expect("validated native roster"),
            )
            .unwrap_or_else(|error| output::fatal(&error))
    });
    if options.development_restore || options.development_board {
        let assigned = assigned.as_mut().unwrap_or_else(|| {
            output::fatal("a development board needs a selected original Apple board")
        });
        let target = development_hardware_model(&mut assigned.tree)
            .unwrap_or_else(|error| output::fatal(&error));
        if options.development_restore {
            output::arguments(format_args!(
                "DEVELOPMENT RESTORE hw-model={target} FDR failures remain logged and unprovisioned\n"
            ));
        } else {
            output::arguments(format_args!(
                "DEVELOPMENT BOARD hw-model={target}, as the disk's system was installed\n"
            ));
        }
    }
    assigned
}

/// `--native-bootstrap-check` and `--native-shared-check`: each started
/// processor's doorbell, descriptors and host state, the MMIO aperture's
/// shootdown and the shared-kernel fixture. Both stop the engine.
#[cfg(feature = "diagnostics")]
fn check_processors(
    boot: Boot<'_>,
    host: &mut OpenedHost,
    executors: &crate::native_smp::executor::Executors,
    sender: &crate::apic::Apic,
) -> ! {
    let Boot {
        handoff,
        options,
        native_processors,
    } = boot;
    let OpenedHost {
        owner: ref mut host_owner,
        mmio: native_mmio,
        ram: ref worker_ram,
        ..
    } = *host;
    for processor in executors.processors() {
        // SAFETY: BSP owns its ICR, physical AP/private descriptors ready.
        let doorbells = unsafe { processor.check_doorbell(sender, handoff.tsc_hz) }
            .unwrap_or_else(|_| output::fatal("native AP doorbell did not complete"));
        let observed = processor.observation();
        let descriptors = processor.descriptors();
        output::arguments(format_args!(
            "NATIVE DESCRIPTORS slot={} rsp={:#x} gdt={:#x} idt={:#x} tr={:#x} gs={:#x} retained=boot-lifetime\n",
            processor.slot(),
            descriptors.rsp,
            descriptors.gdt,
            descriptors.idt,
            descriptors.task,
            descriptors.gs,
        ));
        output::arguments(format_args!(
            "NATIVE HOST slot={} apic={:#x} cr3={:#x} cr0={:#x} cr4={:#x} efer={:#x} pat={:#x} doorbells={}\n",
            processor.slot(),
            processor.apic_id(),
            observed.cr3,
            observed.cr0,
            observed.cr4,
            observed.efer,
            observed.pat,
            doorbells,
        ));
    }
    if handoff.native_resources.cores == 1 && executors.processors().is_empty() {
        output::arguments(format_args!(
            "CHECK native-shootdown SKIP reason=no-remote-processor\n"
        ));
    } else if let Some(mmio) = &native_mmio {
        let waiter = executors
            .processors()
            .first()
            .unwrap_or_else(|| output::fatal("the shootdown check requires a started AP"));
        // SAFETY: both processors keep the live loader root. This diagnostic
        // owns the host's devices and only reads bus 0's first function.
        let generation = unsafe {
            waiter.check_driver_wait(handoff.root, sender, handoff.tsc_hz, || {
                mmio.check_shootdown()
            })
        }
        .unwrap_or_else(|error| output::fatal(error))
        .unwrap_or_else(|error| {
            output::fatal(format_args!(
                "the MMIO aperture's shootdown failed: {error:?}"
            ))
        });
        output::arguments(format_args!(
            "CHECK native-shootdown PASS generation={generation} processors={} waiter=driver-lock-if0\n",
            executors.processors().len()
        ));
        // SAFETY: the BSP still owns the diagnostic's configuration space.
        // It reads the mapped page before handing the sole lease to the AP.
        let (scope, identity) = unsafe { mmio.check_shootdown_mapping() }
            .unwrap_or_else(|_| output::fatal("AP shootdown diagnostic mapping refused"));
        let bsp = host::shootdown()
            .0
            .unwrap_or_else(|| output::fatal("the BSP has no shootdown slot"));
        // SAFETY: the sole read completed on the BSP and no consumer remains.
        unsafe {
            scope.retire_remotely(|mapping| {
                waiter.check_aperture_retire(mapping, sender, handoff.tsc_hz)
            })
        }
        .unwrap_or_else(|error| output::fatal(error));
        let processors = &crate::native_mmio::PROCESSORS;
        let retired = processors.requested();
        if identity == u32::MAX || retired <= generation || processors.acknowledged(bsp) < retired {
            output::fatal("AP shootdown did not receive the BSP's acknowledgement");
        }
        output::arguments(format_args!(
            "CHECK native-shootdown AP-origin PASS generation={retired} bsp=acknowledged waiter=mailbox-if0\n"
        ));
    }
    if options.native_shared_check {
        // SAFETY: the bounded fixture owns all source RAM and frame
        // loans; all AP returns are acquired before any borrowed release.
        unsafe {
            crate::native_smp::kernel_check::check(
                handoff,
                native_processors.expect("validated native roster"),
                executors,
                host_owner,
                sender,
                worker_ram,
            )
        }
        .unwrap_or_else(|error| output::fatal(error));
        output::terminate(0x10);
    }
    output::arguments(format_args!(
        "CHECK native-bootstrap PASS physical_cores={} owned_APs={}; guest SMP execution unqualified\n",
        handoff.native_resources.cores,
        executors.processors().len(),
    ));
    output::terminate(0x10);
}

/// The qualified native topology of the selected source board, which
/// `active_workers` PEs run: none for an authored single-PE image.
fn source_topology<'a>(
    loaded_source: Option<&'a bundle::source::Intake>,
    loaded_tree: Option<&bundle::live_tree::LiveTree>,
    board: Option<&board::Board>,
    full_profile: &CpuProfile,
    active_workers: usize,
) -> Option<topology::Source<'a>> {
    match (loaded_source, loaded_tree, board) {
        (Some(intake), Some(live), Some(source_board)) => {
            let boot = source_board
                .boot_processor
                .as_ref()
                .expect("validated source boot PE");
            let identity = intake
                .topology_identity(full_profile.chip)
                .unwrap_or_else(|error| output::fatal(&error));
            let prepared = match identity.profile.soc {
                0x8112 => topology::Source::t8112_assigned(
                    intake.original(),
                    live,
                    identity,
                    boot.affinity,
                    active_workers,
                ),
                0x6020..=0x6022 => topology::Source::t6020_assigned(
                    intake.original(),
                    live,
                    identity,
                    boot.affinity,
                    active_workers,
                ),
                0x6000 => topology::Source::t6000_assigned(
                    intake.original(),
                    live,
                    identity,
                    boot.affinity,
                    active_workers,
                ),
                _ => Err(refuse!(
                    "native assigned topology for this source family is not qualified"
                )),
            };
            Some(prepared.unwrap_or_else(|error| output::fatal(&error)))
        }
        (None, None, None) if active_workers == 1 => None,
        (None, None, None) => {
            output::fatal("an authored multi-PE image requires an explicit qualified topology")
        }
        _ => output::fatal("selected bundle source, live tree and board must be retained together"),
    }
}

/// The board of the assigned topology's DeviceTree, whose boot PE must be
/// the one the host's boot processor runs and the source handed off.
fn assigned_board(
    handoff: &Handoff,
    assigned: &topology::Prepared<'_>,
    full_profile: &CpuProfile,
    boot_processor: usize,
) -> board::Board {
    let candidate = assigned.tree.serialize();
    let parsed = board::board(&candidate).unwrap_or_else(|error| output::fatal(&error));
    let boot = parsed
        .boot_processor
        .as_ref()
        .unwrap_or_else(|| output::fatal("assigned topology has no running boot PE"));
    let join = assigned
        .join(boot.affinity)
        .unwrap_or_else(|error| output::fatal(&error));
    if boot.cpu != join.logical
        || join.worker != 0
        || assigned
            .plan
            .pes()
            .iter()
            .find(|pe| pe.boot)
            .map(|pe| pe.logical)
            != Some(join.logical)
    {
        output::fatal("prepared boot PE differs from the actual assigned BSP");
    }
    if full_profile.processors.get(boot_processor) != assigned.profile.processors.get(boot.cpu) {
        output::fatal("assigned boot identity differs from the original source handoff");
    }
    output::arguments(format_args!(
        "NATIVE ASSIGNMENT original_boot={} assigned_boot={} physical_cores={} PEs={} boot_path={} removed={} pmgr_harvesting={}\n",
        boot_processor,
        boot.cpu,
        handoff.native_resources.cores,
        assigned.joins.len(),
        assigned.receipt.boot_path,
        assigned.receipt.removed.len(),
        match assigned.receipt.harvesting {
            Some(mode) => alloc::format!("{mode}"),
            None => "source".into(),
        }
    ));
    parsed
}

/// Apply the PMGR's resource admission from the DeviceTree the guest boots
/// with, and give the modeled NOR `--nor`'s image.
fn admit_board(
    board: &mut Option<board::Board>,
    tree: Option<&[u8]>,
    hidden_devices: &[String],
    nor_image: Option<stela_soc_data::nor::Image>,
) {
    if let (Some(board), Some(tree)) = (board.as_mut(), tree)
        && let Some(states) = board.power_states.as_mut()
    {
        let unavailable = states
            .apply_admission(tree, hidden_devices)
            .unwrap_or_else(|error| {
                output::fatal(format_args!(
                    "the PMGR resource admission evidence is inconsistent: {error}"
                ))
            });
        output::arguments(format_args!(
            "DEVICES pmgr unavailable-resources={unavailable}\n"
        ));
    }
    if let Some(image) = nor_image {
        match board.as_mut().and_then(|board| board.spi_nor.as_mut()) {
            Some(spi) => spi.image = image,
            None => output::fatal("--nor was supplied but this DeviceTree exposes no modeled NOR"),
        }
    }
}

/// The cold plan of the memory cache's controls for a cacheless frontend:
/// the board's direct memory cache, else its memory cache, else none.
fn memory_resources(
    board: &board::Board,
    canonical_ram: &alloc::sync::Arc<stela_engine::memory::RegisteredSystemRam>,
    programmed: stela_soc_data::amcc::Programmed,
) -> Option<MemoryResources> {
    if let Some(direct) = board.direct_memory_cache.as_ref() {
        use stela_soc::machine::memory_resources::t6000_cold;
        // Equal nonzero software quota weights; these are policy for a
        // new cacheless frontend, never a measured Apple reset image.
        let configuration =
            t6000_cold::Configuration::zeroed_control_image(direct.apertures.len(), [1; 32])
                .unwrap_or_else(|error| output::fatal(&error));
        let plan =
            t6000_cold::Plan::prepare_ap_frontend(board, canonical_ram, programmed, &configuration)
                .unwrap_or_else(|error| output::fatal(&error));
        Some(MemoryResources::T6000Cold(plan))
    } else if let Some(descriptor) = board.t6020_memory.as_ref() {
        use stela_soc::machine::memory_resources::t6020::cold;
        use stela_soc::mcc::t6020::Configuration;
        let controller = board
            .memory_controller
            .as_ref()
            .unwrap_or_else(|| output::fatal("T602x memory cache has no AMCC descriptor"));
        let power = board
            .power_states
            .as_ref()
            .unwrap_or_else(|| output::fatal("T602x memory cache has no PMGR power states"));
        let layout = descriptor
            .layout()
            .unwrap_or_else(|error| output::fatal(&error));
        // Cleared software controls: policy for a new cacheless frontend,
        // never a measured Apple reset image.
        let configuration = Configuration::clear_software_controls(layout);
        // A refused plan leaves the controller unmodeled, reported once, as
        // the board was before this owner existed.
        match cold::Plan::prepare_ap_frontend(
            controller,
            descriptor,
            power,
            canonical_ram,
            programmed,
            &configuration,
        ) {
            Ok(plan) => Some(MemoryResources::T6020Cold(plan)),
            Err(error) => {
                output::arguments(format_args!("UNMODELED T602x memory cache: {error}\n"));
                None
            }
        }
    } else if board.memory_cache.is_some() {
        use stela_soc::machine::{
            memory_resources::t8112::cache::ZeroWayConfiguration, t8112_cold,
        };
        let configuration = t8112_cold::Configuration::clear_software_controls(
            ZeroWayConfiguration::DisableArgument,
        )
        .unwrap_or_else(|error| output::fatal(&error));
        let plan =
            t8112_cold::Plan::prepare_ap_frontend(board, canonical_ram, programmed, &configuration)
                .unwrap_or_else(|error| output::fatal(&error));
        Some(MemoryResources::T8112Cold(plan))
    } else {
        None
    }
}

/// Bind the native PMP services of a cacheless frontend to the canonical
/// RAM, unless the board's PMP system endpoint is unmodeled.
fn bind_native_pmp(
    devices: &mut AppleDevices,
    board: &board::Board,
    intake: &bundle::source::Intake,
    tree: &[u8],
    native_processors: Option<&'static crate::native_smp::firmware::Capture>,
    canonical_ram: &alloc::sync::Arc<stela_engine::memory::RegisteredSystemRam>,
) {
    let refusal = AppleDevices::native_pmp_system_endpoint_refusal(board)
        .unwrap_or_else(|error| output::fatal(&error));
    if let Some(reason) = refusal {
        output::arguments(format_args!("UNMODELED {reason}\n"));
    } else {
        use stela_soc::machine::{ExplicitRuntimeConfiguration, NativePmpClock, SourceProvenance};
        let pmp = board
            .pmp
            .as_ref()
            .unwrap_or_else(|| output::fatal("native memory's PMP descriptor is missing"));
        let source = SourceProvenance::from_trees(intake.original(), tree, pmp)
            .unwrap_or_else(|error| output::fatal(&error));
        let observation = native_processors
            .expect("validated native roster")
            .snapshots[0]
            .get(1, 0)
            .unwrap_or_else(|| {
                output::fatal("native PMP has no actual admitted CPUID leaf1 observation")
            });
        let configuration = ExplicitRuntimeConfiguration::from_observed_cpuid(
            source,
            observation.ebx,
            observation.edx,
        )
        .unwrap_or_else(|error| output::fatal(&error));
        // This is the native Stela Host's configured counter source,
        // with an explicit software offset0, not an Apple frequency observation.
        let clock = NativePmpClock::new(host::fresh_counter, host::COUNTER_HZ as u32, 0)
            .unwrap_or_else(|error| output::fatal(error));
        // SAFETY: cold before first guest/frame publication; same canonical
        // RAM, parked real APs and exclusive closed devices. Every later
        // transfer runs under held/fenced canonical worker sessions.
        unsafe {
            devices.bind_native_pmp_services(
                board,
                alloc::sync::Arc::clone(canonical_ram),
                configuration,
                clock,
            )
        }
        .unwrap_or_else(|error| output::fatal(&error));
    }
}

/// The install's way to Apple's signing service: the answers setup fetched
/// for its requests, then the host network, or the reason there is none.
fn signing_transport(
    handoff: &Handoff,
    host_network: &Option<Result<network::Shared>>,
) -> alloc::boxed::Box<dyn stela_runtime::restore::tss::Transport> {
    let inner: alloc::boxed::Box<dyn stela_runtime::restore::tss::Transport> = match host_network {
        Some(Ok(network)) => alloc::boxed::Box::new(network::Signing::new(network.clone())),
        Some(Err(reason)) => alloc::boxed::Box::new(network::Offline(reason.clone())),
        None => alloc::boxed::Box::new(network::Offline(refuse!(
            "the install opened no network: the USB holds Apple's answers to its signing requests, and this request is not one of them"
        ))),
    };
    match restore::staged_answers(handoff) {
        Some(set) => alloc::boxed::Box::new(stela_runtime::restore::tss::staged::Staging::new(
            set,
            inner,
            alloc::boxed::Box::new(
                |kind: stela_runtime::restore::tss::staged::Kind, sha256: &str| {
                    output::arguments(format_args!(
                        "TSS STAGED kind={} sha256={sha256}\n",
                        kind.name()
                    ));
                },
            ),
        )),
        None => inner,
    }
}

/// The restore the guest's installer runs against `source`: the signing
/// service and guest-facing proxy an install uses, and the restore's mode.
fn prepare_restore(
    boot: Boot<'_>,
    source: restore::Source,
    usb: stela_soc::machine::UsbId,
    tree: Option<&[u8]>,
    host_network: &Option<Result<network::Shared>>,
    fdr_storage: Option<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
) -> restore::Experiment {
    let Boot {
        handoff, options, ..
    } = boot;
    // A remote image's first reads stream from Apple's servers: they run
    // under their own step, which the screen names and whose lines the
    // logs keep, inside a step watchdog segment that its waits keep alive
    // (`remote::Http::wait`).
    let remote = source.remote_reader();
    let opening = remote.as_ref().map(|_| {
        static OPENING: &str = "opening the macOS install image from Apple's servers";
        crate::status::begin("Opening the macOS install image from Apple");
        super::step_watchdog::stage(&OPENING);
        super::step_watchdog::enter();
        output::now()
    });
    let boot_ecid = tree
        .and_then(stela_contracts::adt::Node::root)
        .and_then(|root| root.child("chosen"))
        .and_then(|chosen| chosen.property("unique-chip-id"))
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
        .map(u64::from_le_bytes)
        .filter(|&ecid| ecid != 0);
    // An install signs with Apple's signing service (TSS), for the machine
    // whose ECID the bundle names (`/chosen unique-chip-id`).
    let signer = options.install.is_some().then(|| {
        let ecid = boot_ecid.unwrap_or_else(|| {
            output::fatal(
                "install: the bundle names no machine ECID; on another computer, plug in this \
                 USB and run `stambha repair`",
            )
        });
        stela_runtime::restore::tss::Signer {
            ecid,
            // The restore takes the boot ROM's and the SEP ROM's nonces
            // from the ticket the bundle boots under (`Answers::boot_with`).
            nonces: stela_runtime::restore::tss::Nonces {
                ap: [0; 32],
                sep: [0; 20],
            },
            transport: signing_transport(handoff, host_network),
        }
    });
    // Development restores keep the original DEV-board FDR failure
    // policy without exposing Apple's FDR service. TSS uses the host
    // signer directly; the image reader also owns its own network access
    // independently of this guest reverse proxy.
    let proxy_network = (options.install.is_some() && !options.development_restore)
        .then(|| {
            host_network
                .as_ref()
                .and_then(|network| network.as_ref().ok())
                .cloned()
        })
        .flatten();
    output::arguments(format_args!(
        "RESTORE PROXY wiring host={} ready={} enabled={}\n",
        host_network.is_some(),
        matches!(host_network, Some(Ok(_))),
        proxy_network.is_some()
    ));
    let mode = match (
        &options.install,
        options.update_restore,
        options.development_restore,
    ) {
        (Some(_), false, true) => restore::Mode::DevelopmentInstall,
        (Some(_), false, false) => restore::Mode::Install,
        (Some(_), true, false) => restore::Mode::Update,
        (Some(_), true, true) => restore::Mode::DevelopmentUpdate,
        (None, _, false) => restore::Mode::Study,
        _ => unreachable!("validated restore-mode combination"),
    };
    let experiment = restore::Experiment::new(
        source,
        usb,
        handoff,
        mode,
        options.restore_identity,
        match options.verify_on_read {
            true => Verify::OnRead,
            false => Verify::Full,
        },
        restore::Services {
            signer,
            fdr_storage,
            network: proxy_network,
            kept: host_network
                .as_ref()
                .and_then(|network| network.as_ref().ok())
                .cloned(),
            signing_network: matches!(host_network, Some(Ok(_))),
        },
    )
    .unwrap_or_else(|error| {
        // Reads that gave up before the guest stop with their plain reason,
        // the technical one in the log before it.
        let gave_up = remote
            .as_ref()
            .and_then(|remote| remote.borrow().gave_up().cloned());
        if let Some(gave_up) = gave_up {
            output::arguments(format_args!(
                "REMOTE IMAGE gave up before the guest: {error}\n"
            ));
            output::fatal(gave_up)
        }
        output::fatal(format_args!("restore preparation failed: {error}"))
    });
    if let (Some(remote), Some(opened)) = (remote, opening) {
        super::step_watchdog::leave();
        super::step_watchdog::clear_stage();
        let received = remote.borrow().received();
        output::arguments(format_args!(
            "REMOTE IMAGE opened before the guest: received={received} ms={}\n",
            output::millis_since(opened)
        ));
        crate::status::done(&format!(
            "{} MB read, {} s",
            received.div_ceil(1 << 20),
            output::millis_since(opened).div_ceil(1000)
        ));
    }
    experiment
}

/// The boot processor's installed host, with what the later phases need.
struct InstalledHost {
    owner: host::HostOwner,
    apic_hz: u64,
    /// The TSC origin every physical executor shares.
    tsc_base: u64,
}

/// Install the boot processor's host state over `ram`, and run the bounded
/// diagnostics that stop on it.
fn install_host(handoff: &'static Handoff, options: &Options, ram: &[RamRange]) -> InstalledHost {
    #[cfg(not(feature = "diagnostics"))]
    let _ = options;
    let cores = handoff.native_resources.cores as usize;
    let partition = crate::native_smp::resources::partition(
        cores,
        cores,
        0,
        handoff.code.bytes,
        handoff.pool.bytes,
    )
    .unwrap_or_else(|error| output::fatal(error));
    let native_tsc_base = host::rdtsc();
    let config = Config {
        ram: ram.to_vec(),
        pool_physical: handoff.pool.physical,
        pool_bytes: partition.pool_bytes,
        window_root: handoff.root,
        loader_tables: &handoff.native_loader_tables,
        code_virtual: layout::code(handoff.code.bytes),
        code_physical: handoff.code.physical,
        code_bytes: partition.code_bytes,
        code_parts: handoff.native_resources.code_parts,
        window: (partition.window_bytes != 0).then(|| {
            (
                layout::code(handoff.code.bytes) + partition.window_offset,
                handoff.code.physical + partition.window_offset,
                partition.window_bytes,
            )
        }),
        tsc_base: native_tsc_base,
        tsc_hz: handoff.tsc_hz,
        apic_base: handoff.apic_base,
        placement: handoff.placement,
        bounce: Some((layout::bounce(), handoff.bounce)),
    };
    crate::status::begin("Installing the host processor state");
    // SAFETY: once on the BSP, with interrupts off and owned native resources. Keep the
    // processor-local state through every native call and handler.
    let host_owner = unsafe { host::install(config) }.unwrap_or_else(|error| output::fatal(error));
    #[cfg(feature = "diagnostics")]
    let mut host_owner = host_owner;
    #[cfg(feature = "diagnostics")]
    if options.native_bootstrap_check {
        host::fp_diagnostic::check(&mut host_owner.host())
            .unwrap_or_else(|error| output::fatal(error));
    }
    let apic_hz = host::statistics().apic_hz;
    crate::status::done("");
    InstalledHost {
        owner: host_owner,
        apic_hz,
        tsc_base: native_tsc_base,
    }
}

/// The firmware's ACPI namespace and the owned MMIO permission, each `None`
/// when the host does not check, which is reported. The device interrupt
/// registry is attached here too, or its refusal reported.
struct Platform {
    acpi: Option<&'static aml::HostAcpi>,
    mmio: Option<&'static crate::native_mmio::Source>,
    remappers: &'static remapping::Remappers,
    /// Affine runtime/source remain held through paused/quarantined frames.
    /// Its producer services require their own complete admission graph.
    /// Without it, the screen's reason why.
    work: core::result::Result<&'static kernel_work::KernelWork, alloc::string::String>,
}

/// # Safety
/// The post-EBS diagnostic exclusively owns the conventional HDA controller
/// and entire original HPET, including firmware/SMM, reset and comparator
/// exclusion. It runs on the installed BSP before APs or other drivers start.
#[cfg(feature = "diagnostics")]
unsafe fn check_audio(
    handoff: &'static Handoff,
    owner: &mut host::HostOwner,
    source: &crate::native_mmio::Source,
    mode: stela_boot_core::options::AudioCheck,
) -> Result<()> {
    use crate::native_clock::Prepared;
    let audio = handoff
        .storage
        .handoff()
        .ok_or(refuse!("the loader found no host device handoff"))?;
    let identity = owner
        .root_identity()
        .map_err(|error| refuse!("audio root identity: {error}", ?error))?;
    // SAFETY: original loader root on the installed BSP. The audio handoff's
    // low ECAM, BAR and DMA addresses are usable only while this guard is held.
    let _root = unsafe { storage::RestoreRoot::enter(handoff.root) };
    // SAFETY: same real source and CPU, with the explicit complete controller
    // handoff. No AP, other driver or outside HPET writer can enter here.
    let hpet = unsafe { source.take_hpet(identity) }
        .map_err(|error| refuse!("audio HPET handoff: {error}", ?error))?;
    let prepared = Prepared::exclusive_native_hpet(hpet)
        .map_err(|error| refuse!("audio HPET counter: {error}", ?error))?;
    let counter = prepared
        .hpet_counter()
        .ok_or(refuse!("audio HPET counter unavailable"))?
        .clone();
    let result = prepared
        .pci_minimum()
        .map_err(|error| refuse!("audio HPET minimum: {error}", ?error))
        .and_then(|minimum| {
            // SAFETY: the caller supplied the complete HDA handoff and the
            // loader root still maps its exclusive ECAM/BARs and DMA tail.
            unsafe { crate::audio_check::run(&audio, mode, minimum) }
        });
    drop(prepared);
    let retired = (|| {
        let mut counter = alloc::sync::Arc::try_unwrap(counter)
            .map_err(|_| refuse!("audio retained an HPET timing user"))?;
        // SAFETY: the only timer was scoped to the diagnostic, and unique
        // counter ownership proves no retained provider/reader remains.
        unsafe { counter.retire() }
            .map_err(|error| refuse!("audio HPET retirement: {error}", ?error))?;
        drop(counter);
        source
            .join_hpet()
            .map_err(|error| refuse!("audio HPET join: {error}", ?error))
    })();
    match (result, retired) {
        (Err(error), Err(retire)) => Err(refuse!("{error}; also {retire}", %error, %retire)),
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => {
            output::arguments(format_args!("AUDIO CHECK passed\n"));
            Ok(())
        }
    }
}

/// The kernel work clock: the invariant TSC, which reads fastest and needs
/// no controller, else the HPET when this boot retained the whole block.
/// Attach checks the local timer's quiescence and ARAT before publishing.
///
/// # Safety
/// The installed BSP owns the existing local timer and IDT, before any
/// native driver or AP, and a retained HPET's complete handoff.
unsafe fn service_clock(
    handoff: &Handoff,
    host_owner: &mut host::HostOwner,
    native_mmio: Option<&crate::native_mmio::Source>,
) -> Result<crate::native_clock::Installed, stela_drivers::platform::work::WorkError> {
    let identity = host_owner.root_identity()?;
    match crate::native_clock::Prepared::tsc(handoff.tsc_hz) {
        // SAFETY: the caller's timer/IDT handoff; the TSC has no owner.
        Ok(tsc) => unsafe { crate::native_clock::Installed::attach_native(identity, tsc) },
        // SAFETY: the caller's timer/IDT and retained HPET handoffs.
        Err(_) => native_mmio.map_or(
            Err(stela_drivers::platform::work::WorkError::Unavailable),
            |source| unsafe { source.install_service_clock() },
        ),
    }
}

/// The firmware takeover runs ([`start_platform`]): no log is open, the
/// boot processor runs alone and no GPU driver has touched the screen.
static TAKEOVER: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether the firmware takeover runs, whose only record of a hang that no
/// watchdog ends (system management code, an access that never completes)
/// is what the screen shows.
pub(crate) fn in_takeover() -> bool {
    TAKEOVER.load(core::sync::atomic::Ordering::Relaxed)
}

/// One part of the firmware takeover begins: the screen names it, a step
/// watchdog stop inside it would name `stage`, and the watchdog's limit
/// starts again when a second has passed since it last did.
fn takeover_part(detail: &str, stage: &'static &'static str) {
    crate::status::progress_shown(detail);
    super::step_watchdog::stage(stage);
    super::step_watchdog::progress();
}

/// The `HOST POWER LIMITS` line (`stela_boot_core::host_power_limits`):
/// on Intel the package's power limits in their model-specific registers,
/// read through probes, and in the host bridge's memory-mapped copy, read
/// through the mapping AML's SystemMemory fields use, before the PCI census
/// as `pci_power` reads configuration. Nothing is written.
fn report_power_limits(
    acpi: Option<&'static super::aml::HostAcpi>,
    mmio: Option<&'static crate::native_mmio::Source>,
    root: u64,
) {
    use stela_boot_core::host_power_limits::{
        IntelPackage, MMIO_POWER_LIMIT, amd_line, intel_line, mchbar,
    };
    let identity = core::arch::x86_64::__cpuid(0);
    let intel =
        (identity.ebx, identity.edx, identity.ecx) == (0x756e_6547, 0x4965_6e69, 0x6c65_746e);
    if !intel {
        if [identity.ebx, identity.edx, identity.ecx] == stela_boot_core::msr::AMD_VENDOR {
            output::arguments(format_args!("{}", amd_line()));
        }
        return;
    }
    let limit = host::pmu::read(0x610);
    // The memory-mapped copy, where the host bridge decodes MCHBAR and the
    // package has the register copy at all.
    let mmio_limit = (|| {
        let (acpi, mmio) = (acpi?, mmio?);
        limit?;
        let bridge = stela_drivers::bus::pci::Address {
            segment: 0,
            bus: 0,
            device: 0,
            function: 0,
        };
        let config = |offset| mmio.read_firmware_config(bridge, offset, 4).ok();
        // An Intel host bridge (class 06h, subclass 00h).
        if config(0)? & 0xffff != 0x8086 || config(8)? >> 8 != 0x06_0000 {
            return None;
        }
        let register = mchbar(config(0x48)?, config(0x4c)?)? + MMIO_POWER_LIMIT;
        if !mmio.firmware_owned(register, register + 8) {
            return None;
        }
        // SAFETY: the loader root, which AML's SystemMemory mappings use and
        // which keeps the engine window, on the BSP whose local record is
        // installed, as `gpu::keep_video_bios_table` enters it here.
        let _root = unsafe { super::storage::RestoreRoot::enter(root) };
        let pointer = acpi.firmware_memory(register, 8)?.cast::<u32>();
        // SAFETY: the host bridge's register, outside RAM, mapped uncached
        // by the call above; reads have no effect.
        let (low, high) = unsafe { (pointer.read_volatile(), pointer.add(1).read_volatile()) };
        Some(u64::from(high) << 32 | u64::from(low))
    })();
    let package_status = stela_boot_core::host_clock::PACKAGE_THERM_STATUS
        .implemented()
        // SAFETY: CPUID.06H:EAX[6] enumerates the register; reading has no
        // effect.
        .then(|| unsafe { stela_boot_core::host_clock::PACKAGE_THERM_STATUS.read() });
    let package = IntelPackage {
        units: host::pmu::read(0x606),
        limit,
        mmio_limit,
        info: host::pmu::read(0x614),
        temperature_target: host::pmu::read(0x1a2),
        package_status,
    };
    PACKAGE_BUDGET.store(
        package.budget().unwrap_or(0),
        core::sync::atomic::Ordering::Relaxed,
    );
    output::arguments(format_args!("{}", intel_line(package)));
}

fn start_platform(
    handoff: &'static Handoff,
    host_owner: &mut host::HostOwner,
    options: &mut Options,
    native_processors: Option<&'static crate::native_smp::firmware::Capture>,
) -> Platform {
    // The owned MMIO permission the host devices' services map through. A
    // host it cannot check is reported, and those services refuse.
    // Its time is logged: it walks every mapping the firmware left, which
    // no step's time shows.
    // A freeze here was a screen that stopped after the step before with
    // nothing named (issue 36), so this is a step and names its parts.
    crate::status::begin("Taking over the PC's devices from the firmware");
    TAKEOVER.store(true, core::sync::atomic::Ordering::Relaxed);
    super::aml::follow_brightness_keys(options.brightness_keys);
    // Before the lid's device is found, which reports what follows it.
    super::lid::configure(
        options.lid() == stela_boot_core::options::Lid::Method,
        options.lid_sleep,
    );
    // The step watchdog runs for this whole step, each part named for its
    // stop. It was armed only inside the kernel work's own calls (the
    // firmware's AML), so a part outside them that never returned, the PCI
    // function census or a remapping unit's takeover, hung with no stop.
    // SAFETY: the BSP in the engine's root with its own tables installed,
    // before the APs start and before any producer uses its counters or
    // its APIC's entry.
    unsafe { super::step_watchdog::install(handoff.tsc_hz) };
    super::step_watchdog::enter();
    static REGISTERS: &str = "taking over the PC's devices: memory-mapped registers";
    static VECTORS: &str = "taking over the PC's devices: interrupt vectors";
    static CLOCKS: &str = "taking over the PC's devices: clocks and kernel work";
    static ACPI_TABLES: &str = "the firmware's ACPI tables";
    static PCI_PORTS: &str = "powering on PCI ports through ACPI";
    static PCI_FUNCTIONS: &str = "taking over the PC's devices: stopping its PCI functions";
    static CONTROLLERS: &str =
        "taking over the PC's devices: DMA remapping units and interrupt controllers";
    // First: from here every other processor answers the firmware's SMIs,
    // which its AML, its services and its handlers of Stela's device
    // accesses can raise (`park_before_firmware`).
    static PROCESSORS: &str = "taking over the PC's devices: parking the other processors";
    takeover_part("other processors", &PROCESSORS);
    if let Some(capture) = native_processors {
        // SAFETY: the installed boot processor in the engine's root with
        // interrupts masked; no processor started from the startup page
        // and no AML ran yet.
        unsafe {
            crate::native_smp::executor::park_before_firmware(
                handoff,
                capture,
                super::step_watchdog::progress,
            )
        };
    }
    takeover_part("memory-mapped registers", &REGISTERS);
    let activating = host::rdtsc();
    // SAFETY: this boot's capture, on the installed boot processor before
    // the other host processors start.
    let native_mmio = unsafe { crate::native_mmio::Source::activate(handoff, host_owner) }
        .inspect(|_| {
            output::arguments(format_args!(
                "NATIVE MMIO aperture owned ms={}\n",
                host::rdtsc().wrapping_sub(activating) / (handoff.tsc_hz / 1000).max(1)
            ))
        })
        .inspect_err(|error| {
            output::arguments(format_args!("NATIVE MMIO unavailable: {error:?}\n"));
        })
        .ok()
        .map(|source| &*alloc::boxed::Box::leak(alloc::boxed::Box::new(source)));
    #[cfg(feature = "diagnostics")]
    if let Some(mode) = options.audio_check {
        let source =
            native_mmio.unwrap_or_else(|| output::fatal("audio HPET aperture unavailable"));
        // SAFETY: the explicit audio and whole HPET handoffs were checked at
        // the entry. The sole BSP owns both resources before other devices.
        unsafe { check_audio(handoff, host_owner, source, mode) }.unwrap_or_else(|error| {
            output::arguments(format_args!("AUDIO CHECK failed: {error}\n"));
            output::fatal(format_args!("the audio check failed: {error}"))
        });
    }
    // Without an invariant TSC the HPET is the drivers' minimum delays and
    // the kernel work clock, as Linux falls back to it. A diagnostic that
    // takes the HPET itself keeps it.
    if !crate::cpu::INVARIANT_TSC.present() && options.diagnostic_option().is_none() {
        let result = native_mmio
            .ok_or(refuse!("native MMIO aperture unavailable"))
            .and_then(|source| {
                // SAFETY: firmware has stopped and no diagnostic owns the
                // HPET, so this boot owns the whole controller until
                // shutdown. The installed BSP owns the source before any
                // native driver.
                unsafe { source.install_pci_clock() }
            });
        match result {
            Ok(()) => output::arguments(format_args!("NATIVE PCI HPET retained\n")),
            Err(error) => output::arguments(format_args!("NATIVE PCI HPET unavailable: {error}\n")),
        }
    }
    takeover_part("interrupt vectors", &VECTORS);
    match host_owner
        .root_identity()
        .map_err(|_| stela_drivers::bus::irq::IrqError::WrongCpu)
        .and_then(|identity| {
            // SAFETY: the installed BSP owns the existing IDT and the same
            // all-root APIC mapping before any external route can publish.
            unsafe {
                crate::native_irq::start(
                    layout::physical(handoff.apic_base & crate::apic::BASE_ADDRESS),
                    handoff.tsc_hz,
                    identity,
                )
            }
        }) {
        Ok(()) => output::arguments(format_args!("NATIVE IRQ device vectors attached\n")),
        Err(error) => output::arguments(format_args!("NATIVE IRQ unavailable: {error:?}\n")),
    }
    takeover_part("clocks", &CLOCKS);
    let clock = if options.boots_macos() {
        // SAFETY: this BSP owns the existing timer/IDT before any driver,
        // and the HPET only after its whole-controller handoff above.
        unsafe { service_clock(handoff, host_owner, native_mmio) }
            .inspect_err(|error| {
                output::arguments(format_args!(
                    "NATIVE SERVICE CLOCK unavailable: {error:?}\n"
                ));
            })
            .ok()
            .map(|clock| &*alloc::boxed::Box::leak(alloc::boxed::Box::new(clock)))
    } else {
        None
    };
    // SAFETY: validated BSP handoff, before AP/driver producers.
    let work = match unsafe { kernel_work::KernelWork::prepare(handoff, host_owner, clock) } {
        Ok(work) => {
            #[cfg(feature = "diagnostics")]
            output::arguments(format_args!(
                "NATIVE WORK owned stacks=32 foreground=verified services=unpublished\n"
            ));
            Ok(&*alloc::boxed::Box::leak(alloc::boxed::Box::new(work)))
        }
        // The record keeps this line until the USB log opens again, which
        // the devices' start on the boot stack (`start_devices`) reaches.
        Err(error) => {
            output::arguments(format_args!("NATIVE WORK unavailable: {error}\n"));
            Err(error.reason())
        }
    };
    // The step watchdog's stop names this step: its AML calls are bounded
    // (`aml::bounded`), but an access that never completes is not.
    takeover_part("ACPI tables", &ACPI_TABLES);
    // ACPI hardware mode: a laptop by its FADT's profile runs it unless
    // --no-acpi-hardware; another PC only with --acpi-hardware. The laptop
    // features read whether it runs (`take_laptop_features`).
    let pm_profile = native_mmio.and_then(|mmio| stela_boot_core::laptop::pm_profile(mmio.fadt()));
    PM_PROFILE.store(
        pm_profile.map_or(u32::MAX, u32::from),
        core::sync::atomic::Ordering::Relaxed,
    );
    let hardware = stela_boot_core::acpi_hardware::decide(options, pm_profile);
    options.acpi_hardware = hardware.on();
    output::arguments(format_args!("{}", hardware.line()));
    // Loaded before the PCI census, so PCI ports whose slot power firmware
    // left off are powered on before it (`pci_power`) and the census sees
    // what lies below them; hardware mode follows the census.
    let host_acpi = aml::HostAcpi::start(
        handoff.rsdp,
        handoff.root,
        handoff
            .storage
            .handoff()
            .map(|storage| storage.ecam)
            .unwrap_or_default(),
        native_mmio,
        handoff.tsc_hz,
        work.as_ref().ok().copied(),
        options.acpi_hardware,
    );
    if let Some(acpi) = host_acpi {
        // As an operating system does before it looks for any device.
        static ACPI_DEVICES: &str = "initializing the firmware's ACPI devices (_INI)";
        takeover_part("ACPI devices", &ACPI_DEVICES);
        acpi.initialize_devices();
    }
    static ACPI_PROCESSORS: &str = "reading the processors' idle states through ACPI";
    takeover_part("ACPI processors", &ACPI_PROCESSORS);
    crate::native_idle::install(
        host_acpi.and_then(|acpi| acpi.processor_idle(crate::native_idle::capabilities())),
        options.io_cstates,
    );
    super::power::report_smi_sources(handoff.power.as_ref(), handoff.tsc_hz);
    if let (Some(acpi), Some(mmio)) = (host_acpi, native_mmio) {
        takeover_part("PCI ports", &PCI_PORTS);
        super::pci_power::power_on_ports(acpi, mmio, handoff.tsc_hz);
    }
    let amd_cpu = {
        let vendor = core::arch::x86_64::__cpuid(0);
        (vendor.ebx, vendor.edx, vendor.ecx) == (0x6874_7541, 0x6974_6e65, 0x444d_4163)
    };
    // On AMD, with hardware mode or without, before the census: the path
    // proven on the FA608PP without it, whose policy needs no EC handler,
    // and the only one where AML's PCI configuration writes are admitted, so
    // AMD firmware (`\_SB.ALIB`) can write the Root Complex SMN mailbox. A
    // laptop now runs hardware mode by default, which must not move it.
    let asus_pre_census = amd_cpu;
    if let Some(acpi) = host_acpi
        && asus_pre_census
    {
        acpi.set_asus_thermal_policy(options.asus_mode(), true);
    }
    report_power_limits(host_acpi, native_mmio, handoff.root);
    // Retire the configuration census and park the contained function owners
    // before either SCI publication or remapper takeover.
    takeover_part("PCI functions", &PCI_FUNCTIONS);
    let contained_pci = native_mmio.and_then(|mmio| {
        // Each function's stop is bounded on its own (a pending transaction
        // wait of 700 ms at most), and each one that ends starts the
        // watchdog's limit again: many slow functions are no stuck step.
        // SAFETY: firmware is stopped, APs have not started, and native
        // probing has not published any PCI/controller owner yet.
        match unsafe { mmio.contain_pci(handoff.tsc_hz, super::step_watchdog::progress) } {
            Ok(contained) => {
                output::arguments(format_args!(
                    "HOST PCI contained: {} functions\n",
                    contained.functions()
                ));
                Some(contained)
            }
            Err(error) => {
                output::arguments(format_args!("HOST PCI containment unavailable: {error}\n"));
                mmio.refuse_framebuffer(format!(
                    "the firmware framebuffer's PCI function could not be checked because PCI \
                     containment failed: {error}"
                ));
                None
            }
        }
    });
    if let (Some(screen), Some(mmio)) = (handoff.screen, native_mmio) {
        let refusal = match (&contained_pci, screen.pci_source) {
            (Some(pci), Some(source)) => {
                // SAFETY: the original parked PCI fabric still excludes all
                // competing configuration writers at this point in startup.
                match unsafe { pci.check_framebuffer(source) } {
                    Ok(()) => {
                        output::arguments(format_args!(
                            "HOST GOP PCI source {} BAR{} observed before and after firmware \
                             exit\n",
                            source.address,
                            source.bar.index()
                        ));
                        None
                    }
                    Err(error) => Some(format!(
                        "the firmware framebuffer's PCI function {} changed across firmware \
                         exit or cannot be read ({error:?})",
                        source.address
                    )),
                }
            }
            (Some(pci), None) => {
                let base = screen.base as u64;
                let span = base..base.saturating_add(screen.bytes as u64);
                // SAFETY: as above; no bridge's forwarding is restored yet.
                let apart = match unsafe { pci.screen_apart(span) } {
                    Ok(apart) => apart,
                    Err(error) => {
                        output::arguments(format_args!(
                            "HOST GOP PCI bridge windows unreadable: {error:?}\n"
                        ));
                        stela_boot_core::firmware_screen::BusesApart::none()
                    }
                };
                output::arguments(format_args!(
                    "HOST GOP PCI source unknown: no GOP device path or display function's \
                     BAR holds the firmware framebuffer at {base:#x}; {} buses lie below a \
                     bridge that forwards none of it, and a GPU there leaves the screen to \
                     the adapter showing it; any other GPU ends the firmware screen before \
                     it starts\n",
                    apart.count()
                ));
                mmio.framebuffer_owner_unknown(apart);
                None
            }
            // The containment failure is kept and logged above.
            (None, _) => None,
        };
        if let Some(refusal) = refusal {
            output::arguments(format_args!("HOST GOP PCI source unavailable: {refusal}\n"));
            mmio.refuse_framebuffer(refusal);
        }
    }
    takeover_part("DMA remapping and interrupt controllers", &CONTROLLERS);
    // The remapping units, taken before any host driver starts DMA.
    let mut remappers = match (&contained_pci, handoff.storage.handoff()) {
        // SAFETY: no host driver has started; the loader root maps the ACPI
        // tables and firmware translation was turned off at ExitBootServices.
        (Some(pci), Some(storage)) => unsafe {
            remapping::Remappers::take(
                handoff.rsdp,
                handoff.root,
                storage.dma.clone(),
                pci,
                &handoff.inactive_firmware_units,
                handoff.tsc_hz,
            )
        },
        _ => remapping::Remappers::none(),
    };
    // SAFETY: before any GPU claim, with the loader root that maps the
    // ACPI tables, as the remapping units' were read above.
    unsafe { super::gpu::keep_video_bios_table(handoff.rsdp, handoff.root) };
    // SAFETY: as above; the loader root maps the pages the boot kept.
    unsafe { super::gpu::keep_pci_map(handoff.pci_map, handoff.root) };
    super::gpu::keep_census(handoff.gpu_census);
    // The IOAPICs are the operating system's after ExitBootServices, as
    // every OS takes them: firmware and SMM program no routes at runtime.
    if let Some(pci) = &contained_pci {
        // SAFETY: firmware has exited and no driver or AP has started. The
        // original stopped PCI census and all-unit remapper pins remain held
        // while the sole BSP contains the IOAPICs.
        match unsafe { remappers.install_ioapics(pci) } {
            Ok(units) => output::arguments(format_args!(
                "HOST IOAPIC contained: {units} original controllers in direct delivery\n"
            )),
            Err(error) => output::arguments(format_args!(
                "HOST IOAPIC containment unavailable: {error:?}\n"
            )),
        }
    }
    if let Some(pci) = &contained_pci {
        remappers.forward_pci_bridges(pci);
    }
    let prepared_sci = match (&contained_pci, &handoff.power) {
        (Some(pci), Some(power)) => {
            match aml::sci::Prepared::capture(pci.source(), power.clone()) {
                Ok(prepared) => Some(prepared),
                Err(error) => {
                    output::arguments(format_args!("HOST ACPI SCI unavailable: {error:?}\n"));
                    None
                }
            }
        }
        _ => None,
    };
    if let Some(acpi) = host_acpi {
        // A start that fails or does not finish falls back, said in one
        // line, and the laptop features read that it does not run.
        acpi.activate(prepared_sci, hardware);
        // On Intel laptops, after `activate` so an EC whose RAM is reached
        // through its operation region is installed where hardware mode runs.
        if !asus_pre_census {
            acpi.set_asus_thermal_policy(options.asus_mode(), false);
        }
    }
    super::step_watchdog::clear_stage();
    super::step_watchdog::leave();
    TAKEOVER.store(false, core::sync::atomic::Ordering::Relaxed);
    crate::status::done("");
    Platform {
        acpi: host_acpi,
        mmio: native_mmio,
        remappers: alloc::boxed::Box::leak(alloc::boxed::Box::new(remappers)),
        work,
    }
}

/// The network `--wifi` names, with the secret of the key file the loader
/// read, whose bytes are wiped here. A file it cannot use is reported once,
/// without its contents, and no network is joined. With no `--wifi`, the
/// saved networks, the newest first: the one the startup menu's Wi-Fi page
/// saved last ([`saved_only`]).
fn wifi_network(
    handoff: &Handoff,
    options: &Options,
) -> Option<stela_drivers::net::wifi::network::Network> {
    let Some(ssid) = options.ssid.as_ref() else {
        return saved_only(handoff);
    };
    let path = options
        .wifi_key
        .as_deref()
        .unwrap_or(stela_boot_core::options::DEFAULT_WIFI_KEY);
    let bytes = handoff.wifi_key.bytes as usize;
    if bytes == 0 {
        output::arguments(format_args!(
            "HOST Wi-Fi key {path} is missing, empty or unreadable: the network is not joined\n"
        ));
        return None;
    }
    // SAFETY: the loader left the key's bytes allocated, and only this
    // reads them.
    let key = unsafe {
        core::slice::from_raw_parts_mut(
            layout::physical(handoff.wifi_key.physical) as *mut u8,
            bytes,
        )
    };
    let secret = stela_drivers::net::wifi::network::Secret::parse(key);
    for byte in key.iter_mut() {
        // SAFETY: a byte of the key, which nothing else reads.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
    let secret = match secret {
        Ok(secret) => secret,
        Err(error) => {
            output::arguments(format_args!(
                "HOST Wi-Fi key {path} unusable ({error}): the network is not joined\n"
            ));
            return None;
        }
    };
    let country = options
        .wifi_country
        .as_deref()
        .and_then(|code| code.as_bytes().try_into().ok());
    let alternates = saved_networks(handoff);
    super::network::remember_networks(
        Some(ssid.as_bytes()),
        alternates.iter().map(|alternate| &alternate.ssid[..]),
    );
    let mut network = stela_drivers::net::wifi::network::Network {
        ssid: ssid.as_bytes().to_vec(),
        secret,
        country,
        alternates,
    };
    // The startup menu's Wi-Fi choice for this boot, named in no line.
    if let Some(prefer) = options.wifi_prefer.as_deref() {
        let known = network.prefer(prefer.as_bytes());
        output::arguments(format_args!(
            "HOST Wi-Fi network chosen at the menu: {}\n",
            match known {
                true => "joined first this boot",
                false => "not saved, so the --wifi network is joined first",
            }
        ));
    }
    Some(network)
}

/// The saved networks to join with no `--wifi`: the newest, the line the
/// startup menu's Wi-Fi page wrote last, first, then the others; none when
/// none is saved. With no `--wifi` there is no `--wifi-country`.
fn saved_only(handoff: &Handoff) -> Option<stela_drivers::net::wifi::network::Network> {
    let mut alternates = saved_networks(handoff);
    super::network::remember_networks(None, alternates.iter().map(|alternate| &alternate.ssid[..]));
    let newest = alternates.pop()?;
    output::arguments(format_args!(
        "HOST Wi-Fi no --wifi network: the saved networks are joined, the newest first\n"
    ));
    Some(stela_drivers::net::wifi::network::Network {
        ssid: newest.ssid,
        secret: newest.secret,
        country: None,
        alternates,
    })
}

/// The other saved networks (`options::WIFI_SAVED`) the loader read, whose
/// bytes are wiped here. Lines it cannot use are counted, never shown.
fn saved_networks(handoff: &Handoff) -> Vec<stela_drivers::net::wifi::network::Alternate> {
    let bytes = handoff.wifi_saved.bytes as usize;
    if bytes == 0 {
        return Vec::new();
    }
    // SAFETY: the loader left the file's bytes allocated, and only this
    // reads them.
    let file = unsafe {
        core::slice::from_raw_parts_mut(
            layout::physical(handoff.wifi_saved.physical) as *mut u8,
            bytes,
        )
    };
    let saved = stela_boot_core::wifi_saved::parse(file);
    for byte in file.iter_mut() {
        // SAFETY: a byte of the file, which nothing else reads.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
    output::arguments(format_args!(
        "HOST Wi-Fi saved networks: {} usable, {} unusable lines\n",
        saved.networks.len(),
        saved.unusable
    ));
    saved.networks
}

/// The disk work the loader decided before the firmware exited
/// (`Handoff::disk_writes`): the change Install macOS's disk picker planned
/// for the `--storage` partition's disk, when the picker ran this boot, and
/// the updates of the boot's partitions. The host disks' start does it,
/// once (`storage::prepare`, `storage::update`).
fn disk_writes(handoff: &Handoff) -> stela_runtime::pc::disk_writes::Pending {
    let bytes = handoff.disk_writes.bytes as usize;
    if bytes == 0 {
        return Default::default();
    }
    // SAFETY: the loader left the pending work's bytes allocated, and
    // nothing writes them.
    let encoded = unsafe {
        core::slice::from_raw_parts(
            layout::physical(handoff.disk_writes.physical) as *const u8,
            bytes,
        )
    };
    stela_runtime::pc::disk_writes::Pending::decode(encoded).unwrap_or_else(|| {
        output::fatal(
            "what this start was to write to the PC's disks did not reach Stambha's drivers \
             whole; nothing was written. Start again",
        )
    })
}

/// The whole disk and USB start's bound, which only a stall outside every
/// PCI function's own budget reaches.
const DEVICES_START_US: u64 = 300_000_000;
/// The most network adapters the screen names when none started; the boot
/// log has them all.
const NETWORK_ACCOUNT_LINES: usize = 6;

/// The fail line for a disk and USB start the owned call did not complete.
fn devices_failed(error: &kernel_work::Error) -> alloc::string::String {
    let timed_out = matches!(
        error,
        kernel_work::Error::Work(stela_drivers::platform::work::WorkError::TimedOut)
    );
    stela_boot_core::work_status::devices_failed(
        timed_out,
        DEVICES_START_US / 1_000_000,
        &error.to_string(),
    )
}

/// What the host devices are opened for.
struct Wanted<'a> {
    firmware: Option<alloc::sync::Arc<stela_drivers::firmware::Catalog>>,
    processors: Option<&'static crate::native_smp::firmware::Capture>,
    targets: &'a [&'a Target],
    store: Option<Guid>,
    fdr: Option<Guid>,
    /// Whether the mount's own network is needed.
    network: bool,
}

/// The host devices the engine and the guest use.
struct HostDevices {
    services: Vec<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
    medium: Option<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
    preboot: Option<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
    host_input: Option<input::HostInput>,
    host_usb: Option<usb::HostUsb>,
    host_bluetooth: Option<bluetooth::HostBluetooth>,
    host_network: Option<Result<network::Shared>>,
    usb_disks: Vec<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
    guest_network: Option<network::GuestNetwork>,
    host_disks: storage::HostDisks,
    fdr: Option<alloc::boxed::Box<dyn stela_drivers::block::BlockDevice>>,
    hosted_reims: Option<stela_drivers::probe::reims_hosted::PciTransport>,
}

/// Probe the host's devices once, with the native services when the
/// platform has them, and open the partitions, inputs and networks.
/// Whether the PC is a laptop, from its FADT's profile and the batteries
/// and lid the probe attached, and the laptop features the boot then takes
/// unasked, set in `options` as their options would be
/// ([`stela_boot_core::laptop`]), with one line saying which and why. The
/// trackpad needs a precision touchpad among `inputs` and a port the
/// `guest_disks` left on the guest's hub. `--lid` and `--brightness-keys`
/// were followed from the platform's start; what this takes is followed
/// from here, the brightness keys' outputs attached now as hardware mode
/// attached them with the option.
fn take_laptop_features(
    options: &mut Options,
    power: &stela_drivers::probe::Power,
    inputs: &[stela_drivers::input::InputDevice],
    guest_disks: usize,
    host_acpi: Option<&'static aml::HostAcpi>,
    mmio: Option<&'static crate::native_mmio::Source>,
) {
    use stela_boot_core::laptop;
    let facts = laptop::Facts {
        pm_profile: mmio.and_then(|mmio| laptop::pm_profile(mmio.fadt())),
        battery: !power.batteries.is_empty(),
        lid: power.lid.is_some(),
        precision_touchpad: inputs.iter().any(|device| device.touch_surface().is_some()),
        trackpad_port: guest_disks
            <= stela_soc::machine::UsbCables::disk_ports(
                options.guest_network,
                options.input,
                true,
                // The speaker never takes the trackpad's port: the mount
                // drops it when the hub is full.
                false,
            ),
        hardware: laptop::hardware(
            match host_acpi {
                Some(acpi) => acpi.hardware_active(),
                None => false,
            },
            options,
        ),
    };
    let plan = laptop::plan(options, facts);
    plan.apply(options);
    output::arguments(format_args!("{}", plan.line()));
    super::lid::configure(
        options.lid() == stela_boot_core::options::Lid::Method,
        options.lid_sleep,
    );
    if plan.takes_brightness_keys() {
        super::aml::follow_brightness_keys(true);
        if let Some(acpi) = host_acpi {
            acpi.attach_brightness_keys();
        }
    }
}

fn start_devices(
    handoff: &Handoff,
    options: &mut Options,
    wanted: &Wanted<'_>,
    host_acpi: Option<&'static aml::HostAcpi>,
    native_mmio: &Option<&'static crate::native_mmio::Source>,
    remappers: &'static remapping::Remappers,
    kernel_work: core::result::Result<&'static kernel_work::KernelWork, &str>,
) -> HostDevices {
    let &Wanted {
        firmware: ref host_firmware,
        processors: native_processors,
        targets,
        store: translation_store,
        fdr: fdr_partition,
        network: wants_network,
    } = wanted;
    let mut fdr_device = None;
    let mut host_usb = None;
    let mut hosted_reims = None;
    let mut host_bluetooth: Option<bluetooth::HostBluetooth> = None;
    let (services, medium, preboot, host_input, host_network, usb_disks, guest_network, host_disks) =
        if targets.is_empty()
            && options.install_source.is_none()
            && options.preboot.is_none()
            && !options.input
            && !wants_network
            && options.usb_storage.is_empty()
            && !options.external_disks
            && !options.guest_network
            && !options.probe_hosted_reims
            && options.hosted_reims_base.is_none()
            && translation_store.is_none()
            && fdr_partition.is_none()
            && options.undo_journal.is_none()
        {
            output::arguments(format_args!("{}", stela_boot_core::laptop::UNREAD));
            (
                Vec::new(),
                None,
                None,
                None,
                None,
                Vec::new(),
                None,
                storage::HostDisks::none(),
            )
        } else {
            let mut storage_handoff = handoff
                .storage
                .handoff()
                .unwrap_or_else(|| output::fatal(stela_boot_core::work_status::NO_DEVICE_ACCESS));
            storage_handoff.firmware = host_firmware.clone();
            // Disks that can signal their completions wake the BSP, which
            // runs the engine's devices.
            let bsp = native_processors.expect("validated native roster");
            let bsp_apic = bsp.processors[bsp.selected[0] as usize].apic_id;
            storage_handoff.completion = host::completion_signal(bsp_apic);
            // Frames reaching a host network adapter make the host's service
            // due on a vector of their own (`host::network_signal`).
            storage_handoff.network = host::network_signal(bsp_apic);
            // A disk step given up to another core's hold wakes it too.
            storage::ring_owed_steps_at(bsp_apic);
            #[cfg(feature = "diagnostics")]
            if options.audio_check.is_some() {
                // The audio check keeps the final slice even after shutdown.
                storage_handoff.dma.end -= crate::audio_check::DMA_BYTES;
            }
            if let Err(reason) = kernel_work {
                output::arguments(format_args!(
                    "NATIVE WORK degraded: devices start on the boot stack, without ACPI methods or a GPU\n"
                ));
                crate::status::info(&stela_boot_core::work_status::foreground(reason));
            }
            crate::status::begin("Starting the PC's disks and USB devices");
            // APST off on every NVMe disk where asked, or after a start whose
            // log shows one fell off PCIe (`nvme_power`).
            {
                let fell =
                    crate::stop_record::from_previous_boot(stela_boot_core::nvme_power::fell_off);
                if let Some(line) =
                    stela_boot_core::nvme_power::line(options.nvme_apst_off, fell.as_ref())
                {
                    output::arguments(format_args!("{line}"));
                    stela_drivers::storage::nvme::set_apst_off(true);
                }
            }
            // Every admitted input is owned or a boot owner.
            // No probe callback can borrow this dispatcher stack on timeout.
            let owned_targets: Vec<_> = targets.iter().map(|target| (**target).clone()).collect();
            let owned_preboot = options.preboot.clone();
            let owned_journal = options.undo_journal;
            let owned_usb = options.usb_storage.clone();
            let owned_wifi = wifi_network(handoff, options)
                .or_else(|| scan_only_wifi(handoff, options, wants_network));
            // A scan-only Wi-Fi chip is the guest's adapter only when no
            // other adapter is (`GuestNetwork::open`).
            let wifi_scan_only = owned_wifi
                .as_ref()
                .is_some_and(stela_drivers::net::wifi::network::Network::is_scan_only);
            let owned_iphone_tethering = options.iphone_tethering;
            let owned_writes = disk_writes(handoff);
            let external = options.external_disks.then(|| {
                stela_soc::machine::UsbCables::disk_ports(
                    options.guest_network,
                    options.input,
                    options.guest_trackpad().is_some(),
                    // Disks come before the speaker, which the mount drops
                    // when the hub has no port left.
                    false,
                )
                .saturating_sub(owned_usb.len())
            });
            let root = handoff.root;
            let heap = handoff.heap.physical..handoff.heap.physical + handoff.heap.bytes;
            let tsc_hz = handoff.tsc_hz;
            let host_clock = storage_handoff.clock;
            let captures = handoff.storage.captures;
            let mmio = *native_mmio;
            let medium_partition = options.install_source;
            let store_esp = options.store_esp;
            let log_partition = handoff.log_partition.map(Guid);
            let usb4_approved = options.usb4_approved.clone();
            let boot_disk = handoff.boot_disk().map(alloc::string::String::from);
            let device_skips = handoff.device_skips;
            let device_needs = handoff.device_needs;
            let audio = options.audio;
            let usb_audio = options.usb_audio;
            // Each PCI function's start has its own budget
            // (`stela_drivers::probe::DEVICE_START_US`) and is given up past
            // it; this whole bound only catches a stall outside every
            // function's start, so it leaves room for several given up.
            let open = move || {
                let native = mmio.map(|mmio| {
                    services::Services::new(mmio, remappers, host_acpi, heap, tsc_hz, usb4_approved)
                });
                let targets: Vec<_> = owned_targets.iter().collect();
                // SAFETY: one admitted foreground task under the work
                // dispatcher's loader-root/driver guard, or the boot stack
                // under the same guard when no owned stack exists. Owned
                // handoff, inputs and kept services survive completion or
                // quarantine.
                unsafe {
                    storage::open(
                        &storage_handoff,
                        captures,
                        root,
                        native
                            .as_ref()
                            .map(|native| native as &dyn stela_drivers::probe::NativeServices),
                        &storage::Selection {
                            targets: &targets,
                            pending: &owned_writes,
                            medium: medium_partition,
                            preboot: owned_preboot.as_ref(),
                            store: translation_store,
                            store_esp,
                            log: log_partition,
                            fdr: fdr_partition,
                            journal: owned_journal,
                            usb_disks: &owned_usb,
                            wifi: owned_wifi.as_ref(),
                            iphone_tethering: owned_iphone_tethering,
                            external,
                            boot_disk: boot_disk.as_deref(),
                            device_skips,
                            device_needs,
                            audio,
                            usb_audio,
                        },
                    )
                }
            };
            let opened = match kernel_work {
                Ok(work) => work
                    .call_owned(DEVICES_START_US, open)
                    .map_err(|error| devices_failed(&error)),
                // Without owned stacks the start runs here, on the boot
                // stack, under the same host-driver guard the owned call
                // takes. Each function keeps its own start budget, whose
                // waits are the drivers' own; only the whole bound, which
                // needs a continuation to leave, is not there.
                Err(_) => {
                    // SAFETY: the loader's live root on the BSP, with no
                    // driver guard held; nothing else runs the drivers.
                    let _root = unsafe { storage::RestoreRoot::enter(root) };
                    Ok(open())
                }
            };
            let storage::Opened {
                services,
                medium,
                preboot,
                store,
                log,
                fdr,
                journal,
                mut inputs,
                mut links,
                network_account,
                gpus,
                gpu_companions,
                chipset,
                gpu_ports,
                usb,
                bluetooth: host_controller,
                usb_disks,
                disks,
                power,
            } = opened
                .unwrap_or_else(|error| output::fatal(error))
                .unwrap_or_else(|refused| {
                    let error = refused.refusal;
                    let passed = storage::check_passed();
                    if !passed {
                        output::arguments(format_args!("host storage refusal: {error}\n"));
                    }
                    // The USB's log, when its disk was found, keeps the
                    // step's lines before the stop.
                    if let Some(log) = refused.log {
                        crate::log_file::resume(log);
                    }
                    if passed {
                        output::finished(&error.to_string());
                    }
                    output::fatal(format_args!("host storage could not be opened: {error}"))
                });
            // Before the lid's line, which says what follows it, and the
            // input and the trackpad's cabling, which read the options.
            take_laptop_features(
                options,
                &power,
                &inputs.devices,
                usb_disks.len(),
                host_acpi,
                mmio,
            );
            // Whether the PC runs on its battery, which the choice of the
            // Intel driver reads (`intel_driver::kept_on_battery`).
            #[cfg(feature = "intel")]
            let on_battery = power.ac.as_ref().and_then(|ac| ac.online()) == Some(false);
            if let Some(acpi) = host_acpi {
                acpi.retain_power(power);
            }
            // The disks' step ends with what it found before the GPU's
            // begins, which would end it without.
            let count = |count: usize, one: &str, many: &str| {
                format!("{count} {}", if count == 1 { one } else { many })
            };
            let partitions = count(
                services.len() + usize::from(medium.is_some()),
                "partition",
                "partitions",
            );
            crate::status::done(&match usb_disks.len() {
                0 => partitions,
                disks => format!(
                    "{partitions}, and {} macOS sees as USB drives",
                    count(disks, "disk", "disks")
                ),
            });
            // The log first, as soon as its disk is open: it then holds every
            // line since the engine started (`output::add_log`), and a stall
            // or stop in the GPU's start below is kept on the USB.
            if let Some(log) = log {
                crate::log_file::resume(log);
            }
            // The update's undo journal, in files of the stick's data
            // partition (`update::journal`).
            if let Some(journal) = journal {
                super::update::keep_stick(journal);
            }
            let work = kernel_work.inspect_err(|reason| {
                if options.boots_macos() {
                    crate::status::warn(&stela_boot_core::work_status::gpu_without_work(reason));
                }
            });
            #[cfg(feature = "nvk")]
            gpu::display::set_hybrid_scanout(options.hybrid_scanout());
            gpu::link::choose(
                options,
                host_firmware
                    .as_deref()
                    .map(|catalog| catalog as &dyn stela_drivers::firmware::Provider),
            );
            #[cfg(feature = "nvk")]
            stela_drivers::gpu::metal::capabilities::set_strict_families(
                options.gpu_strict_families,
            );
            #[cfg(feature = "nvk")]
            stela_drivers::gpu::metal::capabilities::set_ordered_blends(options.gpu_order_blends);
            if options.gpu_order_blends {
                output::arguments(format_args!(
                    "GPU BLENDS ordered with barriers ({})\n",
                    stela_boot_core::options::GPU_ORDER_BLENDS
                ));
            }
            if options.gpu_strict_families {
                output::arguments(format_args!(
                    "GPU FAMILIES strict ({}): a GPU without multisampled storage images stays \
                     out of Apple4 to Apple6\n",
                    stela_boot_core::options::GPU_STRICT_FAMILIES
                ));
            }
            #[cfg(feature = "intel")]
            {
                gpu::intel_guc::set_setting(options.i915_guc());
                // `--intel-gpu-driver xe`: before the census, so every
                // choice of a stack, the claim's among them, sees it. A start
                // after one whose i915 probe never finished has xe drive the
                // GPU too, as Linux binds xe where i915's probe fails, and
                // keeps it while on battery, unless `--intel-gpu-driver`
                // names a driver.
                let choice = options.intel_gpu_driver();
                let hung = crate::stop_record::from_previous_boot(|previous| {
                    use stela_boot_core::intel_driver::{hung_i915_probe, kept_on_battery};
                    hung_i915_probe(previous).or_else(|| kept_on_battery(previous, on_battery))
                });
                if let Some(hung) = &hung {
                    output::arguments(format_args!(
                        "{}",
                        stela_boot_core::intel_driver::fallback_line(choice, hung)
                    ));
                }
                let after_hang =
                    stela_boot_core::intel_driver::after_hung_probe(choice, hung.as_ref());
                stela_boot_core::intel_driver::set_xe_after_hung_probe(after_hang);
                stela_drivers::gpu::i915::set_xe_in_place(
                    choice == stela_boot_core::intel_driver::Choice::Xe || after_hang,
                );
                gpu::intel_guc::set_earlier(handoff.intel_guc_earlier);
            }
            #[cfg(all(feature = "nvk", feature = "intel"))]
            {
                gpu::client::keep_intel_ccs(options.intel_ccs);
                output::arguments(format_args!(
                    "{}\n",
                    stela_boot_core::options::intel_ccs_line(options.intel_ccs)
                ));
            }
            if options.probe_hosted_reims || options.hosted_reims_base.is_some() {
                let work = work.unwrap_or_else(|error| output::fatal(error));
                hosted_reims = prepare_hosted_reims(
                    handoff,
                    options,
                    &gpus,
                    work,
                    mmio,
                    remappers,
                    host_acpi,
                    bsp_apic,
                );
            }
            if options.boots_macos()
                && let Ok(work) = work
                && let Some(mut fallback) = open_gpus(
                    work,
                    mmio,
                    remappers,
                    host_acpi,
                    handoff,
                    host_firmware,
                    (gpus, chipset, gpu_companions, gpu_ports),
                )
            {
                let firmware = handoff
                    .screen
                    .and_then(|screen| screen.pci_source)
                    .map(|source| format!("{}", source.address));
                gpu::serve(
                    handoff.screen.map(|screen| screen.resolution()),
                    firmware.as_deref(),
                    gpu::Sizing {
                        setting: options.display_setting(),
                        ram: handoff.host_ram,
                    },
                    &mut fallback,
                );
                gpu::panel_brightness(host_acpi);
            }
            disks.profile_callbacks(options.profile);
            if let Some(store) = store {
                translations::set_partition(store);
                #[cfg(feature = "nvk")]
                super::pipelines::prepare();
            }
            fdr_device = fdr;
            if usb.firmware_missing() {
                crate::status::info(super::firmware_requests::MISSING);
            }
            host_usb = Some(usb);
            // The guest's controller is the model of Apple's internal USB
            // module, for every boot with host input. The host's controller
            // is not lent raw: the guest's function would carry the host's
            // vendor commands and replies, which BlueTool's chip boot and
            // bluetoothd's bring-up do not take. It is released in the
            // loader's root by its drop (`bluetooth::HostBluetooth::guest`,
            // which says so once, or lends it with `--bluetooth-lend`).
            host_bluetooth =
                bluetooth::HostBluetooth::guest(host_controller, options, handoff.root);
            // With no adapter started, the screen names each one found and
            // why it stayed off, before the steps that need one say so.
            if links.devices.is_empty() && (wants_network || options.guest_network) {
                for line in network_account.iter().take(NETWORK_ACCOUNT_LINES) {
                    crate::status::info(&format!("Network adapter not started: {line}."));
                }
                if let Some(rest) = network_account
                    .len()
                    .checked_sub(NETWORK_ACCOUNT_LINES)
                    .filter(|&rest| rest > 0)
                {
                    crate::status::info(&format!("{rest} more network adapters not started."));
                }
            } else if !links.devices.is_empty() {
                // A wired adapter left off beside one that started is named
                // too, with its IDs: otherwise a card no driver takes looks
                // as if it was not found.
                for line in network_account
                    .iter()
                    .filter(|line| line.contains(" Ethernet: "))
                    .take(NETWORK_ACCOUNT_LINES)
                {
                    crate::status::info(&format!("Ethernet adapter not started: {line}."));
                }
            }
            // A missing network is reported here and refused only by what
            // needs it, so the mount still boots and logs how far it gets.
            // The mount's client picks first, from every adapter: an
            // install needs it, and the guest takes one of the others.
            let network = wants_network.then(|| {
                crate::status::begin("Getting a network address");
                let opened = network::HostNetwork::open(&mut links, host_clock, handoff, options);
                // An install has nothing to do without one, so it waits for
                // a cable or a phone where it stopped before.
                let opened = match (opened, host_usb.as_mut()) {
                    (Err(refusal), Some(usb)) if options.install.is_some() => {
                        network::HostNetwork::wait_for_one(
                            refusal,
                            &mut links,
                            usb,
                            &mut inputs.devices,
                            host_clock,
                            handoff,
                            options,
                        )
                    }
                    (opened, _) => opened,
                };
                opened
                    .inspect(|network| crate::status::done(network.describe()))
                    .map(|network| network::Shared(Rc::new(RefCell::new(network))))
                    .inspect_err(|error| {
                        output::arguments(format_args!("host network refusal: {error}\n"));
                        // The step ends with the first line; each adapter's
                        // line and the advice follow on lines of their own.
                        let text = error.to_string();
                        let mut lines = text.lines();
                        crate::status::warn(lines.next().unwrap_or_default());
                        lines.for_each(crate::status::info);
                    })
            });
            // The guest's adapter is its own, one the mount's client left.
            // Without one the Mac boots with no network, which is reported
            // at once and then once a minute with what the host's adapters
            // were. The guest keeps the wired adapters left that can take
            // its station address as spares; the rest are stopped with
            // `links`.
            let mut adapters: Vec<String> = network_account
                .iter()
                .map(|line| network::adapter_account(line, "not started"))
                .collect();
            adapters.extend(match &network {
                Some(Ok(network)) => Some(network::adapter_account(
                    network.0.borrow().describe(),
                    "started, the install's own client holds it",
                )),
                Some(Err(_)) | None => None,
            });
            let guest_network = match options.guest_network {
                true => network::GuestNetwork::open(
                    &mut links,
                    options.wifi_prefer.as_deref().or(options.ssid.as_deref()),
                    wifi_scan_only,
                )
                .inspect_err(|error| {
                    output::arguments(format_args!("guest network refusal: {error}\n"));
                    ident::set(
                        ident::Kind::Network,
                        format_args!(
                            "none: {}",
                            error.to_string().lines().next().unwrap_or_default()
                        ),
                    );
                    network::guest_absent(&error.to_string(), &adapters);
                    // Optional: macOS boots without it.
                    crate::status::info(
                        "macOS starts without a network: no supported network \
                             adapter is free for it",
                    );
                })
                .ok()
                // An installed macOS gets an Ethernet port with no link, so
                // a phone's USB tethering can connect it later. A start
                // whose own client holds the PC's adapter is an install,
                // which keeps what it had.
                .or_else(|| {
                    network.is_none().then(|| {
                        network::GuestNetwork::unplugged(
                            network::unplugged_station(options.ecid),
                            handoff.root,
                        )
                    })
                }),
                false => {
                    adapters.extend(links.devices.iter().map(|device| {
                        network::adapter_account(device.location(), "started, not used")
                    }));
                    network::guest_absent("the guest network is off for this start", &adapters);
                    None
                }
            };
            drop(links);
            (
                services,
                medium,
                preboot,
                if options.input {
                    Some(input::HostInput::new(
                        inputs,
                        options.trackpad == Some(stela_boot_core::options::GuestTrackpad::Off),
                    ))
                } else {
                    // Unused devices are released where their registers and
                    // DMA pages are mapped, as the adapters are.
                    let root = inputs.root;
                    network::in_loader_root(root, || drop(inputs));
                    None
                },
                network,
                usb_disks,
                guest_network,
                disks,
            )
        };
    HostDevices {
        services,
        medium,
        preboot,
        host_input,
        host_usb,
        host_bluetooth,
        host_network,
        usb_disks,
        guest_network,
        host_disks,
        fdr: fdr_device,
        hosted_reims,
    }
}

/// What the boot's options ask of macOS's own Wi-Fi hardware.
fn wifi_native_asked(options: &Options) -> stela_boot_core::wifi_native::Asked {
    stela_boot_core::wifi_native::Asked {
        chip: options.wifi_native,
        port: options.wifi_native_port,
        off: options.no_wifi_native,
    }
}

/// The PCIe Wi-Fi stage of `choice`: the BCM4387 function, the neutral
/// one, or none.
fn native_wifi_stage(
    choice: stela_boot_core::wifi_native::Choice,
) -> Option<stela_loader::devices::NativeWifi> {
    use stela_boot_core::wifi_native::Stage;
    use stela_loader::devices::NativeWifi;
    Some(match choice.stage? {
        Stage::Chip => NativeWifi::Chip,
        Stage::Port => NativeWifi::Port,
    })
}

/// With no Wi-Fi network set, the one the PC's Wi-Fi chips start with so
/// that macOS's own Wi-Fi menu can join a network
/// (`stela_boot_core::wifi_native::scan_only`): none to join, scans only.
/// None where the chips stay untouched as before.
fn scan_only_wifi(
    handoff: &Handoff,
    options: &Options,
    host_client: bool,
) -> Option<stela_drivers::net::wifi::network::Network> {
    if !stela_boot_core::wifi_native::scan_only(
        stela_boot_core::wifi_native::turned_off(
            wifi_native_asked(options),
            handoff.wifi_native_earlier,
        ),
        options.guest_network,
        host_client,
        false,
    ) {
        return None;
    }
    output::arguments(format_args!(
        "HOST Wi-Fi no network set: a supported Wi-Fi chip starts scanning only, for macOS's \
         own Wi-Fi menu (--no-wifi-native leaves it off)\n"
    ));
    let country = options
        .wifi_country
        .as_deref()
        .and_then(|code| code.as_bytes().try_into().ok());
    Some(stela_drivers::net::wifi::network::Network::scan_only(
        country,
    ))
}

fn hosted_reims_placement(
    options: &Options,
    ram: &[RamRange],
    fixed_reims_host: Option<u64>,
    board: Option<&board::Board>,
    tree: Option<&DeviceTree>,
) -> (stela_contracts::reims_hosted::Apertures, Option<u32>) {
    use stela_boot_core::options::HostedReimsIrq;
    use stela_contracts::reims_hosted::Apertures;
    let apertures = options
        .hosted_reims_base
        .and_then(Apertures::at)
        .unwrap_or_else(|| output::fatal("invalid hosted Reims guest address"));
    if ram
        .iter()
        .filter(|ram| Some(ram.host) != fixed_reims_host)
        .any(|ram| apertures.overlaps(ram.guest, ram.bytes))
    {
        output::fatal("hosted Reims apertures overlap guest RAM");
    }
    let vector = options.hosted_reims_irq.map(|requested| {
        let (layout, inputs) = board.map_or_else(
            || (AicLayout::aic2(J473_AIC_EVENT, J473_AIC_TIMESTAMPS), J473_AIC.1),
            |board| (board.aic.layout, board.aic.inputs),
        );
        let occupied = tree.map_or_else(
            || alloc::vec![J473_UART.2, J473_WDT.2],
            |tree| stela_loader::stela_gpu::aic_vectors_in_use(tree)
                .unwrap_or_else(|error| output::fatal(error)),
        );
        let vector = match requested {
            HostedReimsIrq::Auto => layout
                .free_vector(inputs, &occupied)
                .unwrap_or_else(|| output::fatal("hosted Reims has no free AIC vector")),
            HostedReimsIrq::Vector(vector) => vector,
        };
        if occupied.contains(&vector) {
            output::fatal("hosted Reims AIC vector is already assigned");
        }
        vector
    });
    (apertures, vector)
}

fn prepare_hosted_reims(
    handoff: &Handoff,
    options: &Options,
    gpus: &[stela_drivers::gpu::Adapter],
    work: &kernel_work::KernelWork,
    mmio: Option<&'static crate::native_mmio::Source>,
    remappers: &'static remapping::Remappers,
    acpi: Option<&'static aml::HostAcpi>,
    bsp_apic: u64,
) -> Option<stela_drivers::probe::reims_hosted::PciTransport> {
    use stela_drivers::{gpu::Vendor, probe::reims_hosted};
    let mut matches = gpus.iter().filter(|adapter| {
        adapter.vendor == Vendor::Other(reims_hosted::VENDOR)
            && adapter.device == reims_hosted::DEVICE
    });
    let Some(adapter) = matches.next().filter(|_| matches.next().is_none()) else {
        output::fatal("expected one hosted Reims PCI device");
    };
    let mmio = mmio.unwrap_or_else(|| output::fatal("hosted Reims needs native MMIO"));
    let address = adapter.address;
    let heap = handoff.heap.physical..handoff.heap.physical + handoff.heap.bytes;
    let clock = handoff.tsc_hz;
    let usb4_approved = options.usb4_approved.clone();
    let retain = options.hosted_reims_base.is_some();
    let direct_region = (retain
        && handoff.hosted_reims_region.bytes == stela_contracts::reims_hosted::REGION_BYTES)
        .then_some(handoff.hosted_reims_region.physical);
    let event_signal = (retain
        && options.hosted_reims_irq.is_some()
        && options.hosted_reims_irq_mode
            == Some(stela_boot_core::options::HostedReimsIrqMode::Event))
    .then(|| {
        let message = host::gpu_signal(bsp_apic)
            .unwrap_or_else(|| output::fatal("hosted Reims MSI-X: BSP APIC ID unsupported"));
        reims_hosted::GpuSignal {
            message,
            counter: host::gpu_signals,
        }
    });
    // The outer device's wire version, and the apertures, through whichever way it was opened.
    let (transport, [registers, region, doorbells], outer_version) = work
        .call_owned(DEVICES_START_US, move || {
            let native = services::Services::new(mmio, remappers, acpi, heap, clock, usb4_approved);
            if let Some(expected_region) = direct_region {
                let transport = reims_hosted::PciTransport::open_direct_region_with_signal(
                    &native,
                    address,
                    expected_region,
                    event_signal,
                )?;
                let bases = transport.bases()?;
                let version = transport.wire_version();
                Ok((Some(transport), bases, version))
            } else if retain {
                let transport =
                    reims_hosted::PciTransport::open_with_signal(&native, address, event_signal)?;
                let bases = transport.bases()?;
                let version = transport.wire_version();
                Ok((Some(transport), bases, version))
            } else {
                reims_hosted::PciTransport::probe_wire(&native, address)
                    .map(|(version, bases)| (None, bases, version))
            }
        })
        .unwrap_or_else(|error| output::fatal(format_args!("hosted Reims probe work: {error}")))
        .unwrap_or_else(|error| output::fatal(error));
    if let Some(signal) = event_signal {
        output::arguments(format_args!(
            "HOST Reims MSI-X enabled vector={:#x} apic={bsp_apic} addr={:#x} data={:#x}
",
            interrupts::GPU_VECTOR,
            signal.message.address,
            signal.message.data,
        ));
    }
    output::arguments(format_args!(
        "HOST Reims PCI {address}: wire v{outer_version} (guest told v{}) via BAR0={registers:#x} BAR2={region:#x} BAR4={doorbells:#x}\n",
        stela_contracts::reims_hosted::INNER_VERSION
    ));
    transport
}
