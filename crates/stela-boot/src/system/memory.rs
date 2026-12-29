//! Firmware reservations and page-table construction for the engine handoff.
use super::*;
use crate::Result;
use stela_contracts::refuse;

/// [`allocate`] aligned as [`tables::LARGE`], so that its mapping can take
/// large pages.
fn allocate_large(bytes: u64) -> Result<Region> {
    let pages = (bytes + tables::LARGE).div_ceil(PAGE) as usize;
    Ok(Region {
        physical: (firmware::pages(pages)? as u64).next_multiple_of(tables::LARGE),
        bytes,
    })
}

/// The relocated engine image and the host ranges its mappings must reach.
pub(super) struct EngineImage {
    pub image: firmware::Image,
    pub engine: Region,
    pub resident: crate::native_image::ResidentImage,
    pub ram: Vec<(usize, usize)>,
    pub screen: Option<Framebuffer>,
    pub apic: u64,
    pub hosted_reims_region: Region,
    pub placement: Placement,
}

/// Firmware-owned allocations kept by the engine and its native workers.
pub(super) struct EngineMemory {
    /// The engine heap, with an integrated GPU's share at its end.
    pub heap: Region,
    /// The heap bytes for compiled code beside the window
    /// (`host_memory::Sizes::kept`).
    pub kept_code: u64,
    /// The integrated GPU's bound on Linux's pages in `heap`
    /// (`host_memory::page_bound`: its share and the heap's slack past the
    /// heap's floor), the most they hold at once; zero otherwise,
    /// as for a display's pages beside a discrete GPU, which only grow the
    /// heap.
    pub gpu: u64,
    /// The most bytes of pages Linux may hold at once
    /// (`host_memory::page_bound`): the share, or what the heap holds past
    /// its own needs.
    pub pages: u64,
    /// The plan holds Linux to `pages` (`host_memory::held_bound`).
    pub pages_held: bool,
    /// The bytes of Linux's page arenas kept as arenas once made
    /// (`host_memory::arena_keep`).
    pub arena_keep: u64,
    /// The host's free RAM the plan split (`HOST MEMORY free=`), which
    /// says whether the PC is on the low-memory profile
    /// (`host_memory::low_memory`).
    pub free: u64,
    pub native_resources: NativeResources,
    pub native_task_allocations: crate::native_smp::resources::TaskAllocations,
    pub stack: Region,
    pub code: Region,
    pub pool: Region,
    pub handoff_page: Region,
    pub trampoline: u64,
    pub root: u64,
    pub loader_tables: crate::paging::loader::Builder,
    /// The startup page (`NativeResources::sipi`) is boot services memory,
    /// used only once the firmware's processors are stopped
    /// ([`boot_services_sipi_page`]).
    pub sipi_taken: bool,
}

/// Copy and relocate the pristine image into the selected host window.
pub(super) fn prepare_image(
    snapshot: &Snapshot,
    hosted_reims_region: Region,
) -> Result<EngineImage> {
    let image = firmware::Image::loaded()?;
    if image.start != snapshot.start || image.end - image.start != snapshot.bytes {
        return Err(refuse!("image layout changed after the snapshot"));
    }
    let ram = firmware::ram()?;
    let screen = Framebuffer::for_engine()?;
    let apic_base = crate::apic::base_msr();
    let hosted_reims_end = if hosted_reims_region.bytes != 0 {
        let end = hosted_reims_region
            .physical
            .checked_add(hosted_reims_region.bytes)
            .ok_or(refuse!("hosted Reims BAR2 extent overflows"))?;
        if hosted_reims_region.physical == 0
            || !hosted_reims_region.physical.is_multiple_of(tables::LARGE)
            || !hosted_reims_region.bytes.is_multiple_of(tables::LARGE)
            || ram
                .iter()
                .any(|&(start, end_ram)| (start as u64) < end && hosted_reims_region.physical < end_ram as u64)
        {
            return Err(refuse!("hosted Reims BAR2 overlaps RAM or is unaligned"));
        }
        Some(end)
    } else {
        None
    };
    // The physmap reaches RAM, the framebuffer, the local APIC, and any
    // direct-mapped hosted Reims BAR2 region.
    let apic = apic_base & crate::apic::BASE_ADDRESS;
    let top = ram
        .iter()
        .map(|r| r.1 as u64)
        .chain(screen.iter().map(|s| (s.base + s.bytes) as u64))
        .chain(
            screen
                .iter()
                .filter_map(|s| s.flip)
                .map(|r| r as u64 + PAGE),
        )
        .chain(hosted_reims_end)
        .chain(core::iter::once(apic + PAGE))
        .max()
        .unwrap_or(0);
    if top > 1 << crate::cpu::physical_bits() {
        return Err(refuse!(
            "the firmware placed memory above the address width AMD memory encryption leaves"
        ));
    }
    let placement = layout::choose(crate::cpu::LA57.present(), top).ok_or(refuse!(
        "host physical addresses lie beyond what any placement's physmap reaches"
    ))?;
    layout::set(placement);
    let resident = crate::native_image::ResidentImage::allocate(snapshot.bytes, layout::image())
        .map_err(|error| refuse!("engine image allocation failed", %error))?;
    let engine = resident.region();
    // SAFETY: the pristine source and the newly owned, zeroed image allocation
    // are distinct and each covers exactly snapshot.bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(
            snapshot.copy.as_ptr(),
            engine.physical as *mut u8,
            snapshot.bytes,
        );
    }
    relocate(
        engine.physical as usize,
        snapshot.bytes,
        layout::image().wrapping_sub(image.start as u64),
    )?;
    Ok(EngineImage {
        image,
        engine,
        resident,
        ram,
        screen,
        apic,
        hosted_reims_region,
        placement,
    })
}

/// Reserve the engine's working memory and each physical worker's resources.
/// The other cores start from a page below 1 MiB, taken first: a free one,
/// or else a boot services page; firmware that left neither boots on one
/// core. `window` is `--code-window`'s MiB, which replaces the sized code
/// window (`host_memory::with_window`).
pub(super) fn reserve(
    cores: usize,
    ram: &[(usize, usize)],
    window: Option<u64>,
) -> Result<EngineMemory> {
    let (cores, sipi, sipi_taken) = match cores {
        1 => (1, 0, false),
        _ => match sipi_page() {
            Some(page) => (cores, page, false),
            None => match boot_services_sipi_page() {
                Some(page) => {
                    output::arguments(format_args!(
                        "HOST STARTUP PAGE {page:#x} taken from boot services memory: the \
                         firmware left no free page below 1 MiB\n"
                    ));
                    (cores, page, true)
                }
                None => {
                    crate::status::info(&format!(
                        "the firmware left no free memory below 1 MiB to start the other cores \
                         from, so macOS runs on one of this PC's {cores}"
                    ));
                    (1, 0, false)
                }
            },
        },
    };
    let free = free_ram()?;
    let plan = crate::storage::gpu_plan();
    let gpu = plan.memory;
    // A pack read on demand left part of its budget free: the window and
    // the guest share it.
    let room = crate::engine::translations::PACK_ROOM.load(core::sync::atomic::Ordering::Acquire);
    let sizes = stela_boot_core::host_memory::sizes_with_room(free, cores, cores, room, plan)?;
    let sizes = match window {
        Some(mib) => {
            let chosen = stela_boot_core::host_memory::with_window(sizes, mib << 20);
            output::arguments(format_args!(
                "HOST CODE WINDOW requested={mib}M sized={}M chosen={}M guest={}M->{}M{}\n",
                sizes.code.window >> 20,
                chosen.code.window >> 20,
                sizes.guest >> 20,
                chosen.guest >> 20,
                if chosen.code.window >> 20 < mib {
                    " (the guest keeps its floor)"
                } else {
                    ""
                },
            ));
            chosen
        }
        None => sizes,
    };
    // Linux's page bound follows the heap the boot runs with, after any
    // `--code-window`.
    let pages = stela_boot_core::host_memory::page_bound(&sizes, gpu);
    let held = stela_boot_core::host_memory::held_bound(&sizes, plan);
    output::arguments(format_args!(
        "HOST MEMORY free={}M heap={}M code={}M window={}M kept={}M pool={}M guest={}M gpu={}M \
         aperture={}M pages={}{}\n",
        free >> 20,
        sizes.heap >> 20,
        sizes.code.bytes >> 20,
        sizes.code.window >> 20,
        sizes.kept >> 20,
        sizes.pool >> 20,
        sizes.guest >> 20,
        sizes.gpu >> 20,
        sizes.aperture >> 20,
        match held {
            Some(bytes) => format!("{}M", bytes >> 20),
            None => String::from("unbounded"),
        },
        match plan.fallback {
            true => format!(" fallback={}M", sizes.fallback >> 20),
            false => String::new(),
        },
    ));
    output::arguments(format_args!("HOST MEMORY gpu: {}\n", plan.describe(&sizes)));
    output::arguments(format_args!(
        "HOST MEMORY PROFILE {}\n",
        stela_boot_core::host_memory::describe_profile(free, &sizes, plan)
    ));
    let arena_keep = stela_boot_core::host_memory::arena_keep(free, &sizes, gpu);
    output::arguments(format_args!(
        "HOST MEMORY ARENAS {}\n",
        stela_boot_core::host_memory::describe_arena_keep(free, &sizes, gpu)
    ));
    // The carve-out past what the bounds were measured beside counts too.
    let room = stela_boot_core::host_memory::gpu_room(&sizes, plan);
    if gpu.limits_pages() && room < stela_boot_core::host_memory::GPU_FLOOR {
        output::arguments(format_args!(
            "HOST MEMORY the integrated GPU gets {}M of this PC's RAM ({}M with its carve-out \
             past 512M), under the {}M a macOS desktop needs beside the guest's floor: its \
             allocations past it fail as a full GPU's do\n",
            pages >> 20,
            room >> 20,
            stela_boot_core::host_memory::GPU_FLOOR >> 20,
        ));
        let tenths = room / 100_000_000;
        crate::status::warning(&format!(
            "this PC's RAM leaves the graphics built into its processor {}.{} GB; some windows \
             may not draw",
            tenths / 10,
            tenths % 10
        ));
    }
    // Each claimed core owns a full native part. Check both ends before allocation.
    for slot in [0, cores - 1] {
        let part = crate::native_smp::resources::partition(
            cores,
            cores,
            slot,
            sizes.code.bytes,
            sizes.pool,
        )?;
        crate::native_smp::resources::code_part_bytes(part.code_bytes, sizes.code.parts)?;
    }
    // The GPU's pages come from the heap's allocator, held to their share
    // by Linux's page limit, so the share lies in the same region, as do
    // the page tables of the apertures drivers map whole.
    // So is the room an integrated GPU that may draw in a discrete one's
    // place keeps for Linux's pages, which the heap uses while none does.
    let heap = allocate(sizes.heap + sizes.gpu + sizes.aperture + sizes.fallback)?;
    // The engine allocator uses this existing physmap directly. Prove the
    // complete firmware reservation is covered before publishing the handoff.
    if !ram.iter().any(|&(start, end)| {
        start as u64 <= heap.physical
            && heap
                .physical
                .checked_add(heap.bytes)
                .is_some_and(|top| top <= end as u64)
    }) {
        return Err(refuse!("engine heap is outside the retained RAM physmap"));
    }
    let stacks = allocate(STACK_BYTES * cores as u64)?;
    let invocations = allocate(
        crate::native_smp::resources::invocation_stacks(cores)
            .map_err(|_| refuse!("invalid native invocation-stack geometry"))?
            .physical_bytes(),
    )?;
    use crate::native_smp::resources::TaskAllocations;
    let native_task_allocations = TaskAllocations::reserve(
        crate::native_smp::resources::task_stacks(layout::task_stacks())
            .map_err(|_| refuse!("task stack geometry overflow"))?
            .raw_allocation_bytes(),
    )
    .map_err(|error| {
        output::arguments(format_args!("TASK MEMORY allocation failed: {error}\n"));
        "firmware task allocation unavailable"
    })?;
    let native_resources = NativeResources {
        cores: cores as u32,
        code_parts: sizes.code.parts,
        stacks,
        invocations,
        tasks: native_task_allocations.region(),
        sipi,
        ..NativeResources::default()
    };
    let stack = Region {
        physical: native_resources.stacks.physical,
        bytes: STACK_BYTES,
    };
    let code = allocate_large(sizes.code.bytes)?;
    let pool = allocate(sizes.pool)?;
    // The handoff, then the loader's unstored lines (`Handoff::loader_lines`)
    // and the previous boot's (`Handoff::previous_boot`).
    let handoff_page = allocate(
        (size_of::<Handoff>()
            + stela_boot_core::loader_lines::BYTES
            + stela_boot_core::running_record::TAIL_BYTES) as u64,
    )?;
    let trampoline = low_page(MemoryType::LOADER_CODE)?;
    let loader_tables = crate::paging::loader::Builder::new()?;
    let root = loader_tables.root();
    Ok(EngineMemory {
        heap,
        kept_code: sizes.kept,
        // The integrated GPU's bound: its share and the heap's slack, one
        // pool (`host_memory::page_bound`).
        gpu: if gpu.limits_pages() { pages } else { 0 },
        pages,
        pages_held: held.is_some(),
        arena_keep,
        free,
        native_resources,
        native_task_allocations,
        stack,
        code,
        pool,
        handoff_page,
        trampoline,
        root,
        loader_tables,
        sipi_taken,
    })
}

/// The page APs start from (Intel SDM 3A 9.4.4: a SIPI vector names a page
/// below 1 MiB), above the real-mode vector table.
fn sipi_page() -> Option<u64> {
    let page = boot::allocate_pages(
        AllocateType::MaxAddress(0x9f000),
        MemoryType::LOADER_CODE,
        1,
    )
    .ok()?;
    let physical = page.as_ptr() as u64;
    if physical < PAGE {
        // SAFETY: the page just allocated, which nothing references.
        let _ = unsafe { boot::free_pages(page, 1) };
        return None;
    }
    // SAFETY: the allocation is owned by Stela through every AP's lifetime.
    unsafe {
        page.as_ptr().write_bytes(0, PAGE as usize);
    }
    Some(physical)
}

/// A boot services page below 1 MiB for the other cores to start from,
/// when the firmware left no free one (`startup_page`), as Linux takes
/// one. Nothing touches it before boot services end and the firmware's
/// processors are stopped; the final map is checked to still hold it
/// (`startup_page::kept`).
fn boot_services_sipi_page() -> Option<u64> {
    let map = boot::memory_map(MemoryType::LOADER_DATA).ok()?;
    stela_boot_core::startup_page::boot_services_page(
        map.entries()
            .map(|entry| (entry.ty.0, entry.phys_start, entry.page_count)),
    )
}

/// Build the identity root and shared engine window over those reservations.
pub(super) fn map(
    image: &EngineImage,
    memory: &mut EngineMemory,
    runtime: &mut Runtime,
    storage: Option<&stela_drivers::Handoff>,
    native_mmio: Option<&mut crate::native_mmio::Prepared>,
    host_firmware: &crate::host_firmware::Resources,
) -> Result<Storage> {
    let EngineImage {
        image,
        engine,
        ram,
        screen,
        apic,
        hosted_reims_region,
        ..
    } = image;
    let EngineMemory {
        native_resources,
        code,
        trampoline,
        root,
        loader_tables,
        ..
    } = memory;
    let (root, trampoline, apic) = (*root, *trampoline, *apic);
    let cores = native_resources.cores as usize;
    let frames = loader_tables;
    let mut image_rights: Vec<(u64, u64, u64)> = image
        .sections
        .iter()
        .map(|&(start, end, rights)| (start as u64, end as u64, rights))
        .chain(core::iter::once((trampoline, trampoline + PAGE, PRESENT)))
        .chain(runtime.code())
        .collect();
    if native_resources.sipi != 0 {
        image_rights.push((native_resources.sipi, native_resources.sipi + PAGE, PRESENT));
    }
    identity(frames, root, ram, &image_rights)?;
    // The engine's drivers reach the DMA pages through the physmap, which
    // maps RAM alone: pages outside it would fault in a driver call.
    if let Some(storage) = storage
        && !storage.dma.is_empty()
        && !ram
            .iter()
            .any(|&(start, end)| start as u64 <= storage.dma.start && storage.dma.end <= end as u64)
    {
        return Err(refuse!(
            "host DMA pages lie outside the engine's RAM physmap"
        ));
    }
    if let Some(storage) = storage {
        map_devices(frames, root, ram, &storage.mapped)?;
    }
    let mapped = storage
        .as_ref()
        .map_or(&[][..], |storage| &storage.mapped[..]);
    runtime.map(frames, root, ram, mapped)?;
    let storage = match storage {
        Some(storage) => Storage::new(
            storage,
            crate::storage::captures(host_firmware.wifi_observations()),
        )?,
        None => Storage::absent(),
    };
    // The framebuffer is written, never read back, so its writes combine.
    let video = PRESENT | WRITABLE | NX | WRITE_COMBINING;
    if let Some(screen) = screen {
        let start = screen.base as u64 & !(PAGE - 1);
        let end = (screen.base + screen.bytes) as u64;
        tables::map_range(
            frames,
            root,
            start,
            start,
            end.next_multiple_of(PAGE) - start,
            video,
        )?;
        // The registers that flip between its frames are device registers.
        if let Some(registers) = screen.flip {
            let page = registers as u64 & !(PAGE - 1);
            tables::map_page(frames, root, page, page, PRESENT | WRITABLE | NX | UNCACHED)?;
        }
    }
    // The window: the engine image with section rights, heap, stack, code.
    let bytes = engine.bytes;
    let mut page = 0;
    while page < bytes {
        let rights = image.rights(image.start + page as usize);
        let run = (page..bytes)
            .step_by(PAGE as usize)
            .take_while(|&next| image.rights(image.start + next as usize) == rights)
            .count() as u64
            * PAGE;
        tables::map_range(
            frames,
            root,
            layout::image() + page,
            engine.physical + page,
            run,
            rights | tables::GLOBAL,
        )?;
        page += run;
    }
    let data = PRESENT | WRITABLE | NX;
    for slot in 0..cores {
        tables::map_range(
            frames,
            root,
            layout::stack() + slot as u64 * STACK_STRIDE + PAGE,
            native_resources.stacks.physical + slot as u64 * STACK_BYTES,
            STACK_BYTES,
            data | tables::GLOBAL,
        )?;
    }
    // These real LoaderData allocations outlive every root and continuation.
    // Map usable pages only; both guard pages of each slot remain absent.
    // This happens before AP/root clones and grants no execution capability.
    let geometry = crate::native_smp::resources::invocation_stacks(cores)
        .map_err(|_| refuse!("invalid native invocation-stack geometry"))?;
    for index in 0..geometry.count() {
        let slot = geometry
            .slot(layout::invocation_stacks(), index)
            .map_err(|_| refuse!("guarded stack virtual range overflow"))?;
        tables::map_range(
            frames,
            root,
            slot.usable.start,
            native_resources.invocations.physical
                + geometry
                    .physical_offset(index)
                    .map_err(|_| refuse!("guarded stack physical offset overflow"))?,
            slot.usable.end - slot.usable.start,
            data | tables::GLOBAL,
        )?;
    }
    let geometry = crate::native_smp::resources::task_stacks(layout::task_stacks())
        .map_err(|_| refuse!("task stack virtual range overflow"))?;
    let raw = native_resources.tasks;
    let end = raw
        .physical
        .checked_add(raw.bytes)
        .ok_or(refuse!("task stack reservation wraps"))?;
    if raw.bytes != geometry.raw_allocation_bytes() {
        return Err(refuse!("task stack reservation size changed"));
    }
    for index in 0..geometry.count() {
        let slot = geometry
            .slot(index)
            .map_err(|_| refuse!("task stack slot overflow"))?;
        let backing = geometry
            .backing(raw.physical..end, index)
            .map_err(|_| refuse!("task stack backing alignment overflow"))?;
        tables::map_range(
            frames,
            root,
            slot.usable.start,
            backing.start,
            backing.end - backing.start,
            data | tables::GLOBAL,
        )?;
    }
    tables::map_range(
        frames,
        root,
        layout::code(code.bytes),
        code.physical,
        code.bytes,
        PRESENT | tables::GLOBAL,
    )?;
    // The physmap: all RAM, any direct-mapped hosted Reims BAR2, the framebuffer and the local APIC.
    for &(start, end) in ram {
        let (start, end) = (start as u64, end as u64);
        tables::map_range(
            frames,
            root,
            layout::physical(start),
            start,
            end - start,
            data | tables::GLOBAL,
        )?;
    }
    if hosted_reims_region.bytes != 0 {
        tables::map_range(
            frames,
            root,
            layout::physical(hosted_reims_region.physical),
            hosted_reims_region.physical,
            hosted_reims_region.bytes,
            data | tables::GLOBAL,
        )?;
    }
    if let Some(screen) = screen {
        let start = screen.base as u64 & !(PAGE - 1);
        let end = ((screen.base + screen.bytes) as u64).next_multiple_of(PAGE);
        if !ram.iter().any(|r| r.0 as u64 <= start && end <= r.1 as u64) {
            tables::map_range(
                frames,
                root,
                layout::physical(start),
                start,
                end - start,
                video,
            )?;
        }
        if let Some(registers) = screen.flip {
            let page = registers as u64 & !(PAGE - 1);
            tables::map_page(frames, root, layout::physical(page), page, data | UNCACHED)?;
        }
    }
    // The xAPIC page must be strong uncacheable (Intel SDM Vol. 3A 11.4.1);
    // the entry says so rather than relying on the firmware's MTRRs.
    if !ram.iter().any(|r| r.0 as u64 <= apic && apic < r.1 as u64) {
        tables::map_page(frames, root, layout::physical(apic), apic, data | UNCACHED)?;
    }
    // The bounce slot's leaf entries, which the translation helper points
    // at guest frames; until then they map a scratch page.
    for slot in 0..cores {
        for index in 0..2 {
            let scratch = allocate(PAGE)?.physical;
            let address = layout::bounce() + (slot * 2 + index) as u64 * PAGE;
            tables::map_page(frames, root, address, scratch, data)?;
            let entry = tables::entry(frames, root, address, 0, false)?;
            native_resources.bounce[slot][index] =
                entry.ok_or(refuse!("bounce slot unmapped"))? as u64;
        }
    }

    if let Some(prepared) = native_mmio {
        prepared.aperture(frames, root, cores)?;
    }

    Ok(storage)
}
