//! The host storage hook: what `stela.efi` records for the runtime's PC
//! storage drivers before boot services end, and the disk report and check
//! it runs after.
//!
//! `--storage SERIAL:GUID` in `stela.cfg` opens one partition and reports it
//! without writing. `--storage-check SERIAL:GUID` also overwrites the start
//! of that partition with a known pattern, reads it back and reports its
//! hash. Without either option nothing here touches the hardware.
mod bluetooth_platform;
#[cfg(feature = "diagnostics")]
mod media_check;
#[cfg(feature = "diagnostics")]
mod minimum;
use crate::Result;
use stela_boot_core::storage as options;
use stela_contracts::refuse;
use stela_loader::host_firmware::bundle::{NvidiaNotice, Pci, empty_ports, nvidia_notice};
#[cfg(feature = "diagnostics")]
mod reset_check;
pub use options::split;

use crate::{output, paging::Tables};
use alloc::{sync::Arc, vec::Vec};
use core::time::Duration;
use stela_drivers::{
    Clock, Handoff, PlatformCaptures,
    block::BlockDevice,
    bus::{dma::RegionAllocator, pci},
    probe::probe,
};
use stela_runtime::pc::{
    acpi,
    storage::{self, Target},
};
use uefi::{
    boot::{self, AllocateType, MemoryType, OpenProtocolAttributes, OpenProtocolParams},
    mem::memory_map::MemoryMap,
    proto::{
        nvme::{NvmeQueueType, NvmeRequestBuilder, pass_thru::NvmePassThru},
        pci::{configuration::ResourceRangeType, root_bridge::PciRootBridgeIo},
    },
    table::cfg::ConfigTableEntry,
};

/// 24 MiB below 4 GiB: NVMe's bounce buffers, the USB and SATA rings, and
/// each Ethernet controller's 256-descriptor rings, among them up to two
/// Realtek receive rings of Linux's 16 KiB buffers (4 MiB each).
const DMA_PAGES: usize = 6144;
/// The pool where the firmware has no room for [`DMA_PAGES`]: 16 MiB, in
/// which a Realtek receive ring that finds no room for Linux's buffers
/// runs on packed 2 KiB ones.
const DMA_PAGES_LEAST: usize = 4096;
/// `max_host_mem_size_mb`: the most host memory buffer one NVMe controller
/// gets.
const HOST_MEMORY_MAXIMUM: u64 = 128 << 20;
/// Bytes the check writes: several transfers, past one PRP list page.
const CHECK_BYTES: usize = 1024 * 1024 + 3 * 4096;

/// The pool's pages held below 4 GiB at the start ([`hold_dma_early`]),
/// before the heap and the firmware bundle take the firmware's memory: its
/// address and pages, both zero when none is held.
static EARLY_DMA: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static EARLY_DMA_PAGES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Hold the PCI devices' DMA pool below 4 GiB at the start, before the heap
/// and the firmware bundle (over 100 MB) are allocated: on an Insyde laptop
/// (Acer Nitro ANV15-51) the firmware had no 16 MiB below 4 GiB left by the
/// time the PCI devices were found. [`discover`] makes the hold the pool
/// where its own request finds no room, and else gives it back.
/// Runs before the heap exists: nothing here allocates.
pub fn hold_dma_early() {
    for pages in [DMA_PAGES, DMA_PAGES_LEAST] {
        if let Ok(held) = boot::allocate_pages(
            AllocateType::MaxAddress(0xffff_ffff),
            MemoryType::LOADER_DATA,
            pages,
        ) {
            let physical = held.as_ptr() as u64;
            EARLY_DMA.store(physical, core::sync::atomic::Ordering::Relaxed);
            EARLY_DMA_PAGES.store(pages, core::sync::atomic::Ordering::Relaxed);
            output::arguments(format_args!(
                "PCI DMA held {} KiB below 4 GiB at {physical:#x} at the start, for the devices Stambha drives\n",
                pages * crate::paging::PAGE / 1024
            ));
            return;
        }
    }
    output::arguments(format_args!(
        "PCI DMA none held at the start: the firmware has no {} KiB free below 4 GiB already\n",
        DMA_PAGES_LEAST * crate::paging::PAGE / 1024
    ));
}

/// Take the [`hold_dma_early`] pages, once: their address, below 4 GiB, and
/// how many, the caller's from here on; `None` when nothing is held.
fn take_early_dma() -> Option<(u64, usize)> {
    let pages = EARLY_DMA_PAGES.swap(0, core::sync::atomic::Ordering::Relaxed);
    let physical = EARLY_DMA.swap(0, core::sync::atomic::Ordering::Relaxed);
    (physical != 0 && pages != 0).then_some((physical, pages))
}

/// Give the [`hold_dma_early`] pages back to the firmware, once: the pages
/// it gave back, or `None` when nothing was held.
pub(crate) fn release_early_dma() -> Option<usize> {
    let (physical, pages) = take_early_dma()?;
    let held = core::ptr::NonNull::new(physical as *mut u8)?;
    // SAFETY: exactly the pages `hold_dma_early` allocated, untouched, and
    // given back once (the take above clears the hold).
    match unsafe { boot::free_pages(held, pages) } {
        Ok(()) => Some(pages),
        Err(error) => {
            output::arguments(format_args!(
                "PCI DMA early hold at {physical:#x} not given back: {:?}\n",
                error.status()
            ));
            None
        }
    }
}

/// The firmware's free memory below 4 GiB, for the report of a DMA pool
/// that finds no room there: what a fix needs to know.
fn report_low_memory() {
    let Ok(map) = boot::memory_map(MemoryType::LOADER_DATA) else {
        output::arguments(format_args!(
            "PCI DMA below 4 GiB: the firmware's memory map is unavailable\n"
        ));
        return;
    };
    use stela_boot_core::firmware_pages::below;
    let ranges = |types: &[MemoryType]| -> Vec<(u64, u64)> {
        let all: Vec<(u64, u64)> = map
            .entries()
            .filter(|entry| types.contains(&entry.ty))
            .map(|entry| (entry.phys_start, entry.page_count))
            .collect();
        below(&all, 1 << 32)
    };
    let pages = |ranges: &[(u64, u64)]| ranges.iter().map(|&(_, pages)| pages).sum::<u64>();
    let low = ranges(&[MemoryType::CONVENTIONAL]);
    let boot_services = pages(&ranges(&[
        MemoryType::BOOT_SERVICES_CODE,
        MemoryType::BOOT_SERVICES_DATA,
    ]));
    let loader = pages(&ranges(&[MemoryType::LOADER_DATA]));
    drop(map);
    let total = pages(&low);
    output::arguments(format_args!(
        "PCI DMA below 4 GiB: free {} KiB in {} ranges, largest runs in pages {:?}; boot-services {} KiB and loader data {} KiB there\n",
        total * 4,
        low.len(),
        stela_boot_core::firmware_pages::largest(&low, 4),
        boot_services * 4,
        loader * 4
    ));
}

pub struct Prepared {
    handoff: Handoff,
    captures: PlatformCaptures,
    open: Vec<Target>,
    check: Vec<Target>,
    #[cfg(feature = "diagnostics")]
    usb_check: Option<(UsbCheck, minimum::Prepared)>,
}

#[cfg(feature = "diagnostics")]
enum UsbCheck {
    Reset,
    Media,
}

/// The board captures the drivers read after ExitBootServices, taken while
/// firmware variables are reachable; `wifi` comes from the loader's files.
pub fn captures(wifi: stela_drivers::net::wifi::intel::platform::Observations) -> PlatformCaptures {
    PlatformCaptures {
        bluetooth: bluetooth_platform::capture(),
        wifi,
    }
}

/// Whether a function whose probe failed this way could hold a disk: a
/// storage, USB or unnamed device's failure.
pub(crate) fn may_hold_disks(
    devices: &stela_drivers::probe::Devices,
    address: pci::Address,
    error: &stela_drivers::probe::Error,
) -> bool {
    matches!(
        devices.subsystem(address, error),
        "storage" | "USB" | "device"
    )
}

/// Report a PCI function probe could not bring up, by its subsystem.
pub(crate) fn report_failure(
    devices: &stela_drivers::probe::Devices,
    address: pci::Address,
    error: &stela_drivers::probe::Error,
) {
    output::arguments(format_args!(
        "HOST DEVICE FAILED pci={address} ({}) error={error}\n",
        devices.subsystem(address, error)
    ));
}

pub fn rsdp() -> Option<u64> {
    uefi::system::with_config_table(|entries| {
        let find = |guid| entries.iter().find(|entry| entry.guid == guid);
        find(ConfigTableEntry::ACPI2_GUID)
            .or_else(|| find(ConfigTableEntry::ACPI_GUID))
            .map(|entry| entry.address as u64)
    })
}

/// Before ExitBootServices: find ECAM, reserve DMA pages, take the TSC rate
/// and collect the storage controllers' register ranges.
pub fn prepare(
    options: &[u8],
    firmware: Option<Arc<stela_drivers::firmware::Catalog>>,
    captures: PlatformCaptures,
) -> Result<Option<Prepared>> {
    let text = core::str::from_utf8(options).map_err(|_| refuse!("stela.cfg is not UTF-8"))?;
    let (open, check, _) = split(text)?;
    let usb_reset_check = options::reset_requested(text, &open, &check)?;
    let usb_media_check = options::media_requested(text, &open, &check)?;
    options::usb_hpet_handoff(text, usb_reset_check || usb_media_check)?;
    #[cfg(not(feature = "diagnostics"))]
    if usb_reset_check || usb_media_check {
        return Err(refuse!("USB checks require a diagnostics build"));
    }
    if open.is_empty() && check.is_empty() {
        return Ok(None);
    }
    let mut handoff = discover()?;
    handoff.firmware = firmware;
    #[cfg(feature = "diagnostics")]
    let usb_check = if usb_media_check {
        Some((UsbCheck::Media, minimum::Prepared::capture()?))
    } else if usb_reset_check {
        Some((UsbCheck::Reset, minimum::Prepared::capture()?))
    } else {
        None
    };
    Ok(Some(Prepared {
        handoff,
        captures,
        open,
        check,
        #[cfg(feature = "diagnostics")]
        usb_check,
    }))
}

/// The pages host memory buffers take in the DMA pool, for each NVMe
/// controller the firmware drives, as `nvme_setup_host_mem` sizes them:
/// HMPRE capped at `max_host_mem_size_mb`, none when HMMIN exceeds that,
/// and a page for each descriptor list.
fn host_memory_pages() -> usize {
    let Ok(handles) = boot::find_handles::<NvmePassThru>() else {
        return 0;
    };
    let required = |handle| {
        // SAFETY: one Identify Controller while boot services run; the
        // firmware keeps driving the controller.
        let pass_thru = unsafe {
            boot::open_protocol::<NvmePassThru>(
                OpenProtocolParams {
                    handle,
                    agent: boot::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        }
        .ok()?;
        let request = NvmeRequestBuilder::new(pass_thru.io_align(), 0x06, NvmeQueueType::ADMIN)
            .with_timeout(Duration::from_secs(1))
            .with_cdw10(1)
            .with_transfer_buffer(4096)
            .ok()?
            .build();
        let response = pass_thru.controller().execute_command(request).ok()?;
        let identify = response.transfer_buffer()?;
        let pages = |at: usize| {
            let bytes = identify.get(at..at + 4)?;
            Some(u64::from(u32::from_le_bytes(bytes.try_into().ok()?)) * 4096)
        };
        let (preferred, minimum) = (pages(272)?, pages(276)?);
        if preferred == 0 || minimum > HOST_MEMORY_MAXIMUM {
            return None;
        }
        Some(preferred.min(HOST_MEMORY_MAXIMUM) as usize / crate::paging::PAGE + 1)
    };
    handles.iter().copied().filter_map(required).sum()
}

/// The host bridges: each root bridge's segment and bus range, as the
/// firmware decodes them, its `_CRS` bus-number descriptor (Linux reads the
/// same from the PNP0A08 device's AML; the firmware's root bridge protocol
/// reports it before boot services end, when the engine cannot run AML).
fn root_bridges() -> Vec<(u16, core::ops::RangeInclusive<u8>)> {
    let Ok(handles) = boot::find_handles::<PciRootBridgeIo>() else {
        return Vec::new();
    };
    let bridge = |handle| {
        // SAFETY: a read of its configuration while boot services run; the
        // firmware keeps the root bridge.
        let bridge = unsafe {
            boot::open_protocol::<PciRootBridgeIo>(
                OpenProtocolParams {
                    handle,
                    agent: boot::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        }
        .ok()?;
        let segment = u16::try_from(bridge.segment_nr()).ok()?;
        let buses = bridge
            .configuration()
            .ok()?
            .into_iter()
            .find(|descriptor| descriptor.resource_range_type == ResourceRangeType::Bus)?;
        let first = u8::try_from(buses.address_min).ok()?;
        let last = u8::try_from(buses.address_max).unwrap_or(u8::MAX);
        (first <= last).then_some((segment, first..=last))
    };
    handles.iter().copied().filter_map(bridge).collect()
}

/// The most `HOST PCI` lines one census writes; a PC has under 100
/// functions.
const CENSUS_LINES: usize = 256;

/// Whether the firmware PCI census saw a MediaTek Wi-Fi controller the
/// driver takes (MT7921, MT7922 or MT7925), whose rings need a larger
/// 32-bit passthrough DMA pool below 4 GiB
/// (`stela_drivers::net::wifi::mediatek::identity::takes`). On 16 MiB an
/// MT7925, a MECHREVO laptop's MT7922 (#57) and a Ryzen 5 5500U laptop's
/// MT7921 (14c3:7961) each failed `Ring(Memory(OutOfMemory))`.
static MT792X_PRESENT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether the PCI census observed such a controller.
pub(crate) fn mt792x_present() -> bool {
    MT792X_PRESENT.load(core::sync::atomic::Ordering::Relaxed)
}

/// One `HOST PCI` line for each function the firmware lists, with what the
/// drivers will do with it, written while the firmware still stores the
/// boot log: a later report that names only a PCI address then maps to a
/// device. Written once per boot.
fn report_census(functions: &[crate::pci_io::FunctionObservation]) {
    static REPORTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if REPORTED.swap(true, core::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if functions.iter().any(|function| {
        let identity = function.identity();
        stela_drivers::net::wifi::mediatek::identity::takes(identity.vendor, identity.device)
    }) {
        MT792X_PRESENT.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    let displays: Vec<_> = functions
        .iter()
        .map(crate::pci_io::FunctionObservation::identity)
        .filter(|identity| identity.class[0] == 0x03 && identity.address.function == 0)
        .map(|identity| identity.address)
        .collect();
    for function in functions.iter().take(CENSUS_LINES) {
        let identity = function.identity();
        let header = &function.header;
        let word = |offset: usize| u16::from_le_bytes([header[offset], header[offset + 1]]);
        let [base, sub, interface] = identity.class;
        output::arguments(format_args!(
            "HOST PCI {} {:04x}:{:04x} class={base:02x}{sub:02x}{interface:02x} rev={:02x}",
            identity.address, identity.vendor, identity.device, header[8]
        ));
        // Only a type 0 header has its subsystem at 0x2c.
        if header[0x0e] & 0x7f == 0 {
            output::arguments(format_args!(
                " subsystem={:04x}:{:04x}",
                word(0x2c),
                word(0x2e)
            ));
        }
        output::arguments(format_args!(
            ": {}\n",
            stela_drivers::probe::plan(&identity, &displays)
        ));
    }
    if functions.len() > CENSUS_LINES {
        output::arguments(format_args!(
            "HOST PCI {} more functions not listed\n",
            functions.len() - CENSUS_LINES
        ));
    }
    let nvidia: Vec<u16> = functions
        .iter()
        .map(crate::pci_io::FunctionObservation::identity)
        .filter(|identity| identity.vendor == NVIDIA && identity.class[0] == 0x03)
        .map(|identity| identity.device)
        .collect();
    let census = census_pci(functions);
    let driven = drawn_by_other(functions);
    let notice = if driven.is_some() {
        NvidiaNotice::Driven
    } else {
        nvidia_notice(&census)
    };
    if let Some((adapter, stack)) = driven {
        output::arguments(format_args!(
            "HOST GPU: the {} at {}, which this image drives with {}\n",
            adapter.name(),
            adapter.address,
            stack.kernel.driver
        ));
    } else {
        match notice {
            NvidiaNotice::Driven => {}
            NvidiaNotice::Absent => output::arguments(format_args!(
                "UNSUPPORTED host GPU: no NVIDIA display controller among {} PCI functions\n",
                functions.len()
            )),
            NvidiaNotice::NotDriven => output::arguments(format_args!(
                "UNSUPPORTED host GPU: no NVIDIA display controller here is of a chip Stambha drives: {nvidia:04x?}\n"
            )),
            NvidiaNotice::NotYet => output::arguments(format_args!(
                "HOST GPU: no NVIDIA display controller of a chip Stambha drives among {} PCI \
                 functions yet (NVIDIA devices {nvidia:04x?}); {} PCI ports show nothing below \
                 them, and each whose power ACPI reports off is powered on after the firmware's \
                 exit\n",
                functions.len(),
                empty_ports(&census).count()
            )),
        }
    }
    GPU_NOTICE.store(notice as u8, core::sync::atomic::Ordering::Relaxed);
}

/// How the GPUs that will start use this PC's RAM, as the census and the
/// GPU stacks know it before any GPU is claimed, for the memory plan
/// ([`stela_drivers::gpu::selection::memory`], the selection's own rule
/// with every claim taken as made). Each GPU a stack drives is integrated
/// as its driver's table says, or, for a driver that decides by the GPU's
/// IP discovery table, as the graphics version that table lists says, read
/// here through the firmware; where that table is not read, a GPU below its
/// card's own PCIe switch is discrete. A GPU whose kind stays unknown counts
/// as integrated: a share a discrete GPU leaves unused costs the guest that
/// memory, where a heap short of an integrated GPU's pages stops the boot.
/// The firmware's screen is on the function whose BAR holds it; where no
/// function is found, it may be on any GPU, so a GPU that would only show
/// another's frames counts as started. Once per boot.
fn plan_gpu_memory(functions: &[crate::pci_io::FunctionObservation]) {
    use stela_boot_core::host_memory::GpuMemory;
    use stela_drivers::gpu::{
        Adapter, Vendor,
        selection::{self, Found, Memory, Planned},
        stack::GpuStack,
    };
    if GPU_MEMORY.load(core::sync::atomic::Ordering::Relaxed) != 0 {
        return;
    }
    let screen = crate::console::Framebuffer::firmware_function();
    // The bridges the firmware lists, which tell a GPU below its card's own
    // switch where its kind is not read otherwise.
    let bridges: Vec<_> = functions
        .iter()
        .filter_map(|function| {
            stela_boot_core::amd_discovery::Bridge::of(
                function.address.segment,
                function.address.bus,
                &function.header,
            )
        })
        .collect();
    let mut found = Vec::new();
    // The BAR each GPU's driver maps whole, where it does, and its kernel.
    let mut apertures = Vec::new();
    let mut kernels = Vec::new();
    // Each AMD integrated GPU's register BAR, where its carve-out is read
    // (`GpuPlan::carve_out`).
    let mut carve_outs = Vec::new();
    let mut addresses = Vec::new();
    for identity in functions
        .iter()
        .map(crate::pci_io::FunctionObservation::identity)
        .filter(|identity| identity.class[0] == 0x03)
    {
        // The stack and the kind do not depend on the revision.
        let adapter = Adapter {
            address: identity.address,
            vendor: Vendor::from_pci(identity.vendor),
            device: identity.device,
            class: identity.class,
            revision: 0,
        };
        let firmware_screen = match screen {
            Ok(Some(address)) => address == adapter.address,
            Ok(None) => false,
            Err(()) => true,
        };
        addresses.push(adapter.address);
        let stack = match GpuStack::select(&adapter) {
            Ok(stack) => stack,
            Err(_) => {
                found.push(Found {
                    stack: Err("no stack of this image drives it"),
                    firmware_screen,
                });
                apertures.push(None);
                kernels.push(None);
                carve_outs.push(None);
                continue;
            }
        };
        // A GPU known not to start is left out of the plan, as its claim
        // will be refused: an integrated GPU beside it then draws with its
        // full share rather than as its fallback.
        if let Some(why) = stela_boot_core::host_memory::cannot_start(
            identity.vendor,
            identity.device,
            stela_loader::host_firmware::recipes::nvidia_chip(identity.device).is_some(),
        ) {
            output::arguments(format_args!(
                "HOST GPU {} cannot start, {why}: the memory plan leaves it out\n",
                adapter.address
            ));
            found.push(Found {
                stack: Err(why),
                firmware_screen,
            });
            apertures.push(None);
            kernels.push(None);
            carve_outs.push(None);
            continue;
        }
        let (integrated, how) = gpu_kind(stack, &adapter, &bridges);
        output::arguments(format_args!(
            "HOST GPU {} {}{}: {how}\n",
            adapter.address,
            if integrated {
                "integrated, sharing this PC's RAM"
            } else {
                "with memory of its own"
            },
            match stack.draws() {
                true => ", draws",
                false => ", shows only",
            }
        ));
        // The engine's census takes the same kind from the plan
        // (`Planned`), so both select the same GPUs.
        found.push(Found {
            stack: Ok(selection::driven(stack, &adapter, Some(integrated))),
            firmware_screen,
        });
        apertures.push(stack.kernel.aperture.map(|bar| (adapter.address, bar)));
        kernels.push(Some(&stack.kernel));
        carve_outs.push(
            (integrated && stack.kernel.discovered_integrated.is_some())
                .then(|| (adapter.address, (stack.kernel.registers)(&adapter) as u8)),
        );
    }
    let started = stela_drivers::gpu::selection::started(&found);
    let aperture: u64 = started
        .iter()
        .filter_map(|&index| apertures[index])
        .map(|(address, bar)| aperture_tables(address, bar))
        .sum();
    GPU_APERTURE.store(aperture, core::sync::atomic::Ordering::Relaxed);
    GPU_BOUNDED.store(
        stela_drivers::gpu::stack::pages_bounded(
            started.iter().filter_map(|&index| kernels[index]),
        ),
        core::sync::atomic::Ordering::Relaxed,
    );
    GPU_FALLBACK.store(
        selection::integrated_may_draw_instead(&found),
        core::sync::atomic::Ordering::Relaxed,
    );
    let planned_memory = selection::memory(&found);
    let mut planned = Planned::new(planned_memory);
    for (&address, found) in addresses.iter().zip(&found) {
        planned.see(
            address,
            found.stack.ok().and_then(|driven| driven.integrated),
        );
    }
    GPU_CENSUS.try_with(|census| *census = Some(planned));
    let memory = match planned_memory {
        Memory::Own => GpuMemory::Own,
        Memory::Shared => GpuMemory::Shared,
        Memory::Display => GpuMemory::Display,
    };
    // Only an integrated GPU that draws has its carve-out read: the plan
    // counts it nowhere else.
    if memory == GpuMemory::Shared {
        GPU_CARVE_OUT.store(
            started
                .iter()
                .filter_map(|&index| carve_outs[index])
                .map(|(address, registers)| carve_out(address, registers))
                .sum(),
            core::sync::atomic::Ordering::Relaxed,
        );
    }
    if screen.is_err() && memory == GpuMemory::Display {
        output::arguments(format_args!(
            "HOST GPU the firmware's screen is on no function found, so an integrated GPU that \
             would only show it counts as started\n"
        ));
    }
    GPU_MEMORY.store(
        match memory {
            GpuMemory::Own => 1,
            GpuMemory::Shared => 2,
            GpuMemory::Display => 3,
        },
        core::sync::atomic::Ordering::Relaxed,
    );
}

/// The page tables of the BAR `bar` of the GPU at `address`, which its
/// driver maps whole as it starts (`host_memory::aperture_tables`), said in
/// a line. A BAR whose size is not read is taken at 256 MiB, the size of a
/// BAR no Resizable BAR control widened.
fn aperture_tables(address: stela_drivers::bus::pci::Address, bar: u8) -> u64 {
    use stela_boot_core::host_memory;
    const UNRESIZED: u64 = 256 << 20;
    let (bytes, how) = match crate::pci_io::bar_bytes(address, bar) {
        Ok((bytes, how)) => (bytes, alloc::string::String::from(how)),
        Err(why) => (UNRESIZED, alloc::format!("taken as 256M: {why}")),
    };
    let tables = host_memory::aperture_tables(bytes);
    output::arguments(format_args!(
        "HOST GPU {address} has its driver map its BAR {bar} of {}M whole ({how}): {}M of page \
         tables for it\n",
        bytes >> 20,
        tables >> 20
    ));
    tables
}

/// The carve-out of the AMD integrated GPU at `address`, whose register
/// BAR is `registers` (`GpuPlan::carve_out`): the MiB its
/// `RCC_CONFIG_MEMSIZE` reports, said in a line; zero where it is not read.
fn carve_out(address: stela_drivers::bus::pci::Address, registers: u8) -> u64 {
    match crate::pci_io::amd_vram_mib(address, registers) {
        Ok(mib) => {
            output::arguments(format_args!(
                "HOST GPU {address} has a VRAM carve-out of {mib}M (RCC_CONFIG_MEMSIZE), its \
                 own memory beside the share\n"
            ));
            u64::from(mib) << 20
        }
        Err(why) => {
            output::arguments(format_args!(
                "HOST GPU {address} carve-out not read, so the share counts none: {why}\n"
            ));
            0
        }
    }
}

/// Whether the GPU at `adapter` is integrated, by `stack`'s table or its IP
/// discovery table, and how that was told. One whose table is not read is
/// discrete where it sits below its card's own PCIe switch, among
/// `bridges` (`amd_discovery::behind_own_switch`); any other that cannot
/// be told counts as integrated.
fn gpu_kind(
    stack: &stela_drivers::gpu::stack::GpuStack,
    adapter: &stela_drivers::gpu::Adapter,
    bridges: &[stela_boot_core::amd_discovery::Bridge],
) -> (bool, alloc::string::String) {
    use stela_boot_core::amd_discovery;
    let table = stack.kernel.table_integrated(adapter).or_else(|| {
        stack
            .kernel
            .discovered_integrated
            .and_then(|discovered| (discovered.named)(adapter))
    });
    match table {
        Some(integrated) => (
            integrated,
            alloc::format!("{}'s table", stack.kernel.driver),
        ),
        None => match stack.kernel.discovered_integrated.map(|discovered| {
            let registers = (stack.kernel.registers)(adapter) as u8;
            crate::pci_io::amd_graphics_version(adapter.address, registers)
                .map(|graphics| ((discovered.graphics)(graphics), graphics))
        }) {
            Some(Ok((integrated, (major, minor, revision)))) => (
                integrated,
                alloc::format!("graphics {major}.{minor}.{revision} by its IP discovery table"),
            ),
            Some(Err(why)) => amd_discovery::unread_kind(
                amd_discovery::behind_own_switch(
                    adapter.address.segment,
                    adapter.address.bus,
                    bridges,
                ),
                &why,
            ),
            None => (
                true,
                alloc::string::String::from("not known; taken as integrated"),
            ),
        },
    }
}

/// [`plan_gpu_memory`]'s answer: [`GpuMemory::Own`] where no census ran.
///
/// [`GpuMemory::Own`]: stela_boot_core::host_memory::GpuMemory::Own
pub fn gpu_memory() -> stela_boot_core::host_memory::GpuMemory {
    match GPU_MEMORY.load(core::sync::atomic::Ordering::Relaxed) {
        2 => stela_boot_core::host_memory::GpuMemory::Shared,
        3 => stela_boot_core::host_memory::GpuMemory::Display,
        _ => stela_boot_core::host_memory::GpuMemory::Own,
    }
}

/// [`plan_gpu_memory`]'s answer: 0 before it ran, 1 own memory, 2 shared,
/// 3 display beside a discrete GPU.
static GPU_MEMORY: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// The page tables of the apertures the started GPUs' drivers map whole.
static GPU_APERTURE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The carve-outs of the AMD integrated GPUs that start (`GpuPlan::carve_out`).
static GPU_CARVE_OUT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Whether every GPU that starts has a driver whose heap need was measured
/// (`GpuPlan::bounded`).
static GPU_BOUNDED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether an integrated GPU this image draws with may draw in place of the
/// discrete GPU the plan gives the Metal device (`GpuPlan::fallback`).
static GPU_FALLBACK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// What [`plan_gpu_memory`] saw of the display controllers, for the
/// engine's census (`Handoff::gpu_census`).
static GPU_CENSUS: stela_boot_core::screen::Exclusive<
    Option<stela_drivers::gpu::selection::Planned>,
> = stela_boot_core::screen::Exclusive::new(None);

/// The display controllers the memory plan saw and the kinds it took for
/// them; `None` where no census ran.
pub fn gpu_census() -> Option<stela_drivers::gpu::selection::Planned> {
    GPU_CENSUS.try_with(|census| *census).flatten()
}

/// [`plan_gpu_memory`]'s answer with the apertures' tables.
pub fn gpu_plan() -> stela_boot_core::host_memory::GpuPlan {
    stela_boot_core::host_memory::GpuPlan {
        memory: gpu_memory(),
        aperture: GPU_APERTURE.load(core::sync::atomic::Ordering::Relaxed),
        bounded: GPU_BOUNDED.load(core::sync::atomic::Ordering::Relaxed),
        fallback: GPU_FALLBACK.load(core::sync::atomic::Ordering::Relaxed),
        carve_out: GPU_CARVE_OUT.load(core::sync::atomic::Ordering::Relaxed),
    }
}

/// The census's functions as the firmware bundle reads them.
pub(crate) fn census_pci(functions: &[crate::pci_io::FunctionObservation]) -> Vec<Pci> {
    functions
        .iter()
        .filter_map(|function| {
            Pci::from_header(
                function.address.segment,
                function.address.bus,
                &function.header,
            )
        })
        .collect()
}

/// Another vendor's display controller among `functions` and its stack, that
/// this image drives: an image that links another vendor's Vulkan driver
/// drives the display controllers that vendor's kernel driver takes, and one
/// of them is the GPU macOS starts with, so the NVIDIA-only notice does not
/// apply. A controller the kernel driver refuses (an amdgpu-era Radeon left
/// to radeon, an Intel GPU outside xe's table) counts for nothing
/// (`GpuStack::drawing`).
fn drawn_by_other(
    functions: &[crate::pci_io::FunctionObservation],
) -> Option<(
    stela_drivers::gpu::Adapter,
    &'static stela_drivers::gpu::stack::GpuStack,
)> {
    functions
        .iter()
        // The revision names an AMD GPU's market name.
        .map(|function| (function.identity(), function.header[8]))
        .filter(|(identity, _)| identity.vendor != NVIDIA && identity.class[0] == 0x03)
        .find_map(|(identity, revision)| {
            let adapter = stela_drivers::gpu::Adapter {
                address: identity.address,
                vendor: stela_drivers::gpu::Vendor::from_pci(identity.vendor),
                device: identity.device,
                class: identity.class,
                revision,
            };
            stela_drivers::gpu::stack::GpuStack::drawing(&adapter).map(|stack| (adapter, stack))
        })
}

/// The market names of the graphics cards of NVIDIA, AMD and Intel among
/// `functions`.
fn cards(functions: &[crate::pci_io::FunctionObservation]) -> Vec<alloc::string::String> {
    use stela_drivers::gpu::{Vendor, names};
    functions
        .iter()
        .map(|function| (function.identity(), function.header[8]))
        .filter(|(identity, _)| identity.class[0] == 0x03)
        .filter_map(
            |(identity, revision)| match Vendor::from_pci(identity.vendor) {
                Vendor::Other(_) => None,
                vendor => Some(names::name(vendor, identity.device, revision)),
            },
        )
        .collect()
}

/// The page Install macOS opens before its disk picker
/// (`install_caution::Caution`), from a census of the firmware's PCI
/// functions taken now, before the choice: [`discover`]'s comes only after
/// it. `None` when a card Stela drives answers, or when the census cannot be
/// taken, which asks nothing.
pub fn install_caution() -> Option<stela_boot_core::install_caution::Caution> {
    let census = match crate::pci_io::capture() {
        Ok(census) => census,
        Err(error) => {
            output::arguments(format_args!(
                "INSTALL CAUTION not checked: no PCI census ({error:?})\n"
            ));
            return None;
        }
    };
    let functions = &census.functions;
    let other = drawn_by_other(functions).is_some();
    let notice = nvidia_notice(&census_pci(functions));
    let shown = cards(functions);
    let caution = stela_boot_core::install_caution::Caution::new(notice, other, &shown);
    if caution.is_some() {
        output::arguments(format_args!(
            "INSTALL CAUTION {notice:?}: no graphics card Stambha drives among {} PCI functions \
             (shown: {shown:?}); Install macOS asks before its disk picker\n",
            functions.len()
        ));
    }
    caution
}

const NVIDIA: u16 = 0x10de;
/// The [`NvidiaNotice`] the census chose, as its discriminant.
static GPU_NOTICE: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(NvidiaNotice::Driven as u8);

/// What to say before an install or a start when the census ([`discover`])
/// found no NVIDIA display controller Stela drives
/// (`install_caution::gpu_words`).
pub fn gpu_notice_found() -> Option<&'static str> {
    let notice = GPU_NOTICE.load(core::sync::atomic::Ordering::Relaxed);
    [
        NvidiaNotice::Absent,
        NvidiaNotice::NotDriven,
        NvidiaNotice::NotYet,
    ]
    .into_iter()
    .find(|chosen| *chosen as u8 == notice)
    .and_then(stela_boot_core::install_caution::gpu_words)
}

/// What the storage drivers need after ExitBootServices: the ECAM windows,
/// DMA pages below 4 GiB, the TSC rate and every range to map uncached.
/// Runs before ExitBootServices.
pub fn discover() -> Result<Handoff> {
    discover_sizing(true)
}

/// [`discover`] for a run that starts no NVMe driver, the host check's
/// `--bluetooth-check`: no host memory buffer is sized for one, so the
/// firmware's NVMe pass-through is sent no Identify Controller.
#[cfg(feature = "diagnostics")]
pub fn discover_without_nvme() -> Result<Handoff> {
    discover_sizing(false)
}

/// [`discover`], with the pool's room for NVMe host memory buffers sized
/// when `nvme` ([`host_memory_pages`]).
fn discover_sizing(nvme: bool) -> Result<Handoff> {
    let rsdp = rsdp().ok_or(refuse!("firmware has no ACPI tables"))?;
    // SAFETY: the firmware's RSDP, its tables mapped while boot services last.
    let mcfg =
        unsafe { acpi::find(rsdp, b"MCFG") }.map_err(|_| refuse!("no valid ACPI MCFG table"))?;
    let mcfg = acpi::mcfg(mcfg).map_err(|_| refuse!("invalid ACPI MCFG table"))?;
    let bridges = root_bridges();
    let ecam = if bridges.is_empty() {
        output::arguments(format_args!(
            "UNSUPPORTED PCI root bridges unknown: each MCFG window is scanned from its first bus alone\n"
        ));
        mcfg
    } else {
        let rooted = pci::rooted(&mcfg, &bridges);
        for (segment, buses) in &bridges {
            if !rooted
                .iter()
                .any(|window| window.segment == *segment && window.start_bus == *buses.start())
            {
                output::arguments(format_args!(
                    "UNSUPPORTED PCI root bridge {segment:04x}:{:02x}-{:02x} outside every MCFG window: not scanned\n",
                    buses.start(),
                    buses.end()
                ));
            }
        }
        rooted
    };
    let allocate = |pages| {
        boot::allocate_pages(
            AllocateType::MaxAddress(0xffff_ffff),
            MemoryType::LOADER_DATA,
            pages,
        )
        .map(|pages| pages.as_ptr() as u64)
    };
    // Without room for the host memory buffers the controllers run without
    // them, as Linux's do when that allocation fails. They come before the
    // larger pool, whose lack only packs a Realtek ring's buffers.
    let extra = if nvme { host_memory_pages() } else { 0 };
    let sizes = [
        DMA_PAGES + extra,
        DMA_PAGES_LEAST + extra,
        DMA_PAGES,
        DMA_PAGES_LEAST,
    ];
    let first = sizes
        .into_iter()
        .find_map(|pages| allocate(pages).ok().map(|dma| (dma, pages)));
    let (dma, pages) = match first {
        // The pages held at the start go back unused.
        Some(found) => {
            release_early_dma();
            found
        }
        // They are the pool themselves, the same kind of pages this request
        // asks for: given back and asked for again, the firmware could take
        // them in between.
        None => {
            let Some((dma, pages)) = take_early_dma() else {
                report_low_memory();
                return Err(refuse!("firmware has no DMA pages below 4 GiB"));
            };
            output::arguments(format_args!(
                "PCI DMA FALLBACK: the firmware had no room below 4 GiB at this step; the {} KiB held since the start at {dma:#x} are the pool\n",
                pages * crate::paging::PAGE / 1024
            ));
            (dma, pages)
        }
    };
    let mut mapped: Vec<_> = ecam.iter().map(|window| window.range()).collect();
    match crate::pci_io::capture() {
        Ok(census) => {
            for failure in census.failures {
                output::arguments(format_args!(
                    "PCI firmware observation incomplete: {failure}; native owned discovery required\n"
                ));
            }
            report_census(&census.functions);
            plan_gpu_memory(&census.functions);
            for function in census.functions {
                let identity = function.identity();
                if !stela_drivers::probe::claims_identity(&identity) {
                    continue;
                }
                for (bar, regions) in function.bars.into_iter().enumerate() {
                    match regions {
                        Ok(regions) => {
                            for region in regions {
                                if region.resource_type == 0 {
                                    if region.host != region.pci {
                                        output::arguments(format_args!(
                                            "UNSUPPORTED PCI BAR translation {} bar={bar} host={:x?} pci={:x?}; native translated owner required\n",
                                            identity.address, region.host, region.pci
                                        ));
                                    } else {
                                        mapped.push(region.host);
                                    }
                                }
                            }
                        }
                        Err(crate::pci_io::Error::Firmware(uefi::Status::UNSUPPORTED)) => {}
                        Err(error) => output::arguments(format_args!(
                            "PCI firmware BAR observation refused {} bar={bar}: {error}; native owned discovery required\n",
                            identity.address
                        )),
                    }
                }
            }
        }
        Err(crate::pci_io::CaptureFailure::Function(crate::pci_io::Error::Release(status))) => {
            output::arguments(format_args!(
                "PCI firmware resource buffer release failed: {status:?}\n"
            ));
            return Err(refuse!(
                "PCI firmware resource buffer remains retained; handoff refused"
            ));
        }
        Err(error) => output::arguments(format_args!(
            "PCI firmware observation unavailable: {error}; native owned discovery required\n"
        )),
    }

    Ok(Handoff {
        firmware: None,
        completion: None,
        network: None,
        ecam,
        mapped,
        dma: dma..dma + (pages * crate::paging::PAGE) as u64,
        // The boot's one counter rate (`firmware::tsc_hz`), which the engine,
        // the guest's count and the log's times take too.
        clock: Clock {
            ticks_per_microsecond: (crate::firmware::tsc_hz() / 1_000_000).max(1),
        },
    })
}

impl Prepared {
    /// Map ECAM and the controllers' registers uncached.
    pub fn map(&mut self, tables: &mut Tables) -> Result<()> {
        #[cfg(feature = "diagnostics")]
        if let Some((_, clock)) = &mut self.usb_check {
            clock.map(tables)?;
        }
        self.handoff
            .mapped
            .iter()
            .try_for_each(|range| tables.device(range.start as usize, range.end as usize))
    }

    /// After ExitBootServices: bring up the controllers, report every disk,
    /// then open and check the named partitions. Any failure is fatal.
    pub fn run(self, #[cfg(feature = "diagnostics")] root: &crate::paging::ActivatedTables) {
        // SAFETY: one CPU after ExitBootServices; `dma` was reserved for this.
        let mut dma = unsafe { RegionAllocator::new(self.handoff.dma.clone()) };
        #[cfg(feature = "diagnostics")]
        let mut devices = if let Some((check, clock)) = self.usb_check {
            // SAFETY: these explicit USB fixtures own their clocks and
            // controllers, under the standalone root before any device I/O.
            let minimum =
                unsafe { clock.attach(root) }.unwrap_or_else(|error| output::fatal(error));
            let result = match check {
                // SAFETY: exact post-EBS fixture ownership and retained timer.
                UsbCheck::Media => unsafe {
                    media_check::probe_and_rescan(&self.handoff, &mut dma, &self.check[0], minimum)
                },
                // SAFETY: exact post-EBS fixture ownership and retained timer.
                UsbCheck::Reset => unsafe {
                    reset_check::probe_and_reset(&self.handoff, &mut dma, &self.check[0], minimum)
                },
            };
            result.unwrap_or_else(|error| output::fatal(error))
        } else {
            // SAFETY: this handoff describes the running machine and its tables.
            unsafe { probe(&self.handoff, self.captures, &mut dma) }
        };
        #[cfg(not(feature = "diagnostics"))]
        // SAFETY: this handoff describes the running machine and its tables.
        let mut devices = unsafe { probe(&self.handoff, self.captures, &mut dma) };
        for window in &devices.unmapped {
            output::arguments(format_args!("STORAGE UNMAPPED ecam={window:x?}\n"));
        }
        for (address, error) in &devices.failures {
            report_failure(&devices, *address, error);
        }
        for (location, error) in &devices.platform_failures {
            output::arguments(format_args!("PLATFORM FAILED {location}: {error}\n"));
        }
        for (location, status) in &devices.platform_absent {
            output::arguments(format_args!(
                "PLATFORM ABSENT {location}: its _STA is {status:#x}, not fitted or off\n"
            ));
        }
        for (location, why) in &devices.platform_unsupported {
            output::arguments(format_args!("PLATFORM UNSUPPORTED {location}: {why}\n"));
        }
        for (address, warning) in &devices.warnings {
            output::arguments(format_args!("HOST WARNING pci={address}: {warning}\n"));
        }
        for (location, setup) in devices.bluetooth_rom_setups() {
            output::arguments(format_args!("BLUETOOTH ROM {location}: {setup}\n"));
        }
        for (location, error) in devices.bluetooth_failures() {
            output::arguments(format_args!("BLUETOOTH FAILED {location}: {error}\n"));
        }
        output::arguments(format_args!(
            "BLUETOOTH PLATFORM {:?}\n",
            devices.bluetooth_platform.observation
        ));
        for (location, error) in &devices.usb_vendor_failures {
            output::arguments(format_args!("USB VENDOR FAILED {location}: {error}\n"));
        }
        for (location, error) in &devices.usb_vendor_warnings {
            output::arguments(format_args!(
                "USB VENDOR WARNING {location}: {error}; started without its firmware patch\n"
            ));
        }
        for device in &devices.disks {
            let id = device.identity();
            output::arguments(format_args!(
                "STORAGE DEVICE {:?} at {} serial={} model={:?} blocks={} block_size={}\n",
                id.transport,
                id.location,
                stela_contracts::masked::Tail(&id.serial),
                id.model,
                id.blocks,
                id.block_size
            ));
        }
        let targets = self
            .open
            .iter()
            .map(|target| (target, false))
            .chain(self.check.iter().map(|target| (target, true)));
        for (target, write) in targets {
            let mut partition = match storage::open(&mut devices.disks, target) {
                Ok(partition) => partition,
                Err(error) => {
                    output::arguments(format_args!(
                        "STORAGE REFUSED {}:{} {error}\n",
                        stela_contracts::masked::Tail(&target.serial),
                        target.partition
                    ));
                    output::fatal(format_args!("storage target refused: {error}"))
                }
            };
            let disk = partition.disk().clone();
            let blocks = partition.identity().blocks;
            let result = if write {
                storage::check(&mut partition, CHECK_BYTES)
            } else {
                let mut first = alloc::vec![0; disk.block_size as usize];
                partition
                    .read(0, &mut first)
                    .map(|()| stela_formats::sha256(&first))
                    .map_err(storage::StorageError::Device)
            };
            match result {
                Ok(hash) => output::arguments(format_args!(
                    "STORAGE {} {:?} serial={} partition={} blocks={} bytes={} sha256={hash}\n",
                    if write { "CHECKED" } else { "OPENED" },
                    disk.transport,
                    stela_contracts::masked::Tail(&disk.serial),
                    target.partition,
                    blocks,
                    if write {
                        CHECK_BYTES
                    } else {
                        disk.block_size as usize
                    },
                )),
                Err(error) => {
                    output::arguments(format_args!(
                        "STORAGE ERROR {}:{} {error}\n",
                        stela_contracts::masked::Tail(&target.serial),
                        target.partition
                    ));
                    output::fatal(format_args!("storage check failed: {error}"))
                }
            }
        }
    }
}
