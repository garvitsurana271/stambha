//! Load a verified bundle or raw guest image before hardware construction.
use super::*;
use stela_formats::boot_bundle::Nvram;

/// Entry state and bundle provenance kept through machine construction.
pub(super) struct GuestImage {
    pub entry: u64,
    pub x0: u64,
    pub read_only_region: Option<(u64, u64)>,
    pub core_locks: stela_engine::machine::ctrr::CoreLocks,
    pub hidden_devices: Vec<String>,
    pub live_tree: Option<bundle::live_tree::LiveTree>,
    pub source: Option<bundle::source::Intake>,
    pub boot_processor: Option<usize>,
    pub hidden_clpc: Vec<String>,
}

/// Load the image while the caller owns guest RAM and the loader's files.
pub(super) fn load(
    host: &mut impl Host,
    handoff: &Handoff,
    options: &Options,
    built: Option<&[(String, Vec<u8>)]>,
    nvram: Option<Nvram>,
) -> GuestImage {
    // A bundle uses the firmware's framebuffer mode, else the started GPU
    // display's, else the default mode: the device tree's display geometry
    // needs one.
    let framebuffer = options
        .bundle
        .then(|| {
            #[cfg(feature = "nvk")]
            let gpu = gpu::display::taken_size();
            #[cfg(not(feature = "nvk"))]
            let gpu = None;
            let firmware = handoff.screen.map(|screen| screen.resolution());
            let chosen = stela_boot_core::guest_screen::choose(firmware, gpu);
            if let Some(line) = stela_boot_core::guest_screen::line(chosen) {
                output::arguments(format_args!("{line}"));
            }
            display::boot_framebuffer(chosen.0, options.dram_base + options.ram_bytes)
        })
        .flatten();
    if let Some(screen) = &framebuffer {
        output::arguments(format_args!(
            "DISPLAY macOS gets a {}x{} boot screen at display scale {} (/chosen \
             display-scale); macOS reads that only for a built-in panel, so on a monitor the \
             installer's Apple logo takes WindowServer's own first mode\n",
            screen.width,
            screen.height,
            screen.display_scale()
        ));
    }
    if options.bundle {
        crate::status::begin("Loading macOS into memory");
        let files = &handoff.files[..handoff.file_count];
        let dram = bundle::Dram {
            base: options.dram_base,
            backed: options.ram_bytes,
            installed: options.dram_bytes,
        };
        let loaded = match built {
            Some(built) => bundle::load_built(host, built, dram, framebuffer, nvram),
            None => bundle::load(host, files, dram, framebuffer, nvram),
        };
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                output::fatal(format_args!("the boot bundle could not be loaded: {error}"))
            }
        };
        output::arguments(format_args!(
            "BUNDLE regions={} patched={} kept={:?} dram_base={:#x}\n",
            loaded.regions, loaded.patches, loaded.kept, loaded.dram_base
        ));
        let image = GuestImage {
            entry: loaded.pc,
            x0: loaded.x0,
            read_only_region: loaded.read_only_region,
            core_locks: loaded.core_locks,
            hidden_devices: loaded.hidden_devices,
            live_tree: Some(loaded.live_tree),
            source: Some(loaded.source),
            boot_processor: loaded.boot_processor,
            hidden_clpc: loaded.hidden_clpc,
        };
        crate::status::done("");
        image
    } else {
        // SAFETY: the loader keeps this source allocation in the shared physmap.
        let source = unsafe {
            core::slice::from_raw_parts(
                layout::physical(handoff.source.physical) as *const u8,
                handoff.source.bytes as usize,
            )
        };
        #[cfg(feature = "vma2-boot")]
        let entropy_regions = options.virtual_mac().then(|| {
            validate_virtual_mac(options, source).unwrap_or_else(|e| output::fatal(e))
        });
        if !host.write_ram(options.load, source) {
            output::fatal("guest image does not fit guest DRAM at its load address");
        }
        #[cfg(feature = "vma2-boot")]
        if let Some((regions, _)) = entropy_regions {
            // Same entropy source as the installed bundle. Keep all random
            // bytes out of the FAT image, its digest and the boot log.
            for (pa, size) in regions {
                let mut seed = [0u8; 256];
                bundle::entropy(&mut seed[..size]).unwrap_or_else(|e| output::fatal(e));
                if !host.write_ram(pa, &seed[..size]) {
                    output::fatal("VMA2 entropy region is outside RAM");
                }
            }
        }
        output::arguments(format_args!(
            "GUEST IMAGE pa={:#x} bytes={} sha256={}\n",
            options.load,
            source.len(),
            stela_formats::sha256(source),
        ));
        GuestImage {
            entry: options.entry,
            x0: options.x0,
            #[cfg(feature = "vma2-boot")]
            read_only_region: entropy_regions.map(|(_, region)| region),
            #[cfg(not(feature = "vma2-boot"))]
            read_only_region: None,
            core_locks: stela_engine::machine::ctrr::CoreLocks::default(),
            hidden_devices: Vec::new(),
            live_tree: None,
            source: None,
            boot_processor: None,
            hidden_clpc: Vec::new(),
        }
    }
}

#[cfg(feature = "vma2-boot")]
fn validate_virtual_mac(options: &Options, source: &[u8]) -> Result<([(u64, usize); 2], (u64, u64))> {
    use stela_loader::{apple_device_tree::DeviceTree, boot_args};
    use stela_soc::virtio_pci::bridge::vma2::Platform;
    let slice = |address: u64, size: usize| {
        let off = usize::try_from(address.checked_sub(options.load)?).ok()?;
        source.get(off..off.checked_add(size)?)
    };
    let bytes =
        slice(options.x0, boot_args::BYTES).ok_or(refuse!("missing VMA2 boot arguments"))?;
    let args = boot_args::decode(bytes).map_err(|_| refuse!("invalid VMA2 boot arguments"))?;
    let tree = args
        .device_tree
        .checked_sub(args.virt_base)
        .and_then(|off| args.phys_base.checked_add(off))
        .and_then(|pa| slice(pa, args.device_tree_length as usize))
        .ok_or(refuse!("invalid VMA2 tree address"))?;
    let dt = DeviceTree::parse(tree).map_err(|_| refuse!("invalid VMA2 tree"))?;
    let region = |name: &str| {
        let value = &dt.property("/chosen/memory-map", name)?.value;
        let pa = u64::from_le_bytes(value.get(..8)?.try_into().ok()?);
        let size = u64::from_le_bytes(value.get(8..)?.try_into().ok()?);
        slice(pa, usize::try_from(size).ok()?)?;
        (size > 0).then_some((pa, size))
    };
    let (kc, size) = region("BootKC").ok_or(refuse!("invalid BootKC"))?;
    let (tc, bytes) = region("TrustCache").ok_or(refuse!("invalid TrustCache"))?;
    let tree_pa = args.phys_base + (args.device_tree - args.virt_base);
    if Platform::parse(tree).is_none()
        || args.phys_base != options.dram_base
        || args.virt_base % stela_loader::vma2::BLOCK != args.phys_base % stela_loader::vma2::BLOCK
        || args.mem_size != 8 << 30
        || args.mem_size > options.ram_bytes
        || args.mem_size != args.mem_size_actual
        || source.len() as u64 > args.mem_size - (options.load - args.phys_base)
        || args.top_of_kernel_data != options.load + source.len() as u64
        || dt.node("/cpus").is_none_or(|n| n.children.len() != 1)
        || tc != options.load
        || tree_pa.checked_add(tree.len() as u64).is_none_or(|end| end > options.x0)
        || tc.checked_add(bytes).is_none_or(|end| end > kc)
        || kc.checked_add(size).is_none_or(|end| end > tree_pa)
        || options.entry & 3 != 0
        || slice(options.entry, 4).is_none()
        || options.entry < kc || options.entry - kc > size.saturating_sub(4) || size < 4
    {
        return Err(refuse!("VMA2 memory, entry or topology mismatch"));
    }
    output::arguments(format_args!(
        "VMA2 raw validated RAM={} kernel={:#x} args={:#x}\n",
        args.mem_size, options.entry, options.x0
    ));
    let mut regions = [(0, 0); 2];
    for (slot, (name, len)) in regions.iter_mut().zip([("random-seed", 256), ("cl4-entropy", 192)]) {
        let prop = dt.locate("/chosen", name).map_err(|_| refuse!("missing VMA2 entropy property"))?;
        if prop.value_bytes != len || prop.value_offset + len > tree.len() {
            return Err(refuse!("unexpected VMA2 entropy property length"));
        }
        *slot = (tree_pa + prop.value_offset as u64, len);
    }
    let collection = stela_loader::kernel_collection::KernelCollection::parse(
        slice(kc, size as usize).ok_or(refuse!("missing VMA2 collection"))?,
    ).map_err(|_| refuse!("invalid VMA2 collection header"))?;
    let exec = collection.segment("__TEXT_EXEC").ok_or(refuse!("missing VMA2 executable"))?;
    let end = exec.vm_end() - collection.vm_base;
    if collection.image_bytes() != size || exec.initial_protection != 5
        || options.entry - kc < exec.vm_address - collection.vm_base
        || options.entry - kc >= end
        || collection.segments.iter().any(|s| s.vm_address < exec.vm_end() && s.initial_protection & 2 != 0)
    {
        return Err(refuse!("invalid VMA2 read-only kernel layout"));
    }
    // Same (base, byte count) convention as the bundle. Include the cache.
    Ok((regions, (tc, kc + end - tc)))
}
