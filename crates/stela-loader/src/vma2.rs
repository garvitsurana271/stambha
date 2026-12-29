//! VirtualMac2,1 staging, independent of the physical SoC and SPTM layout.
//! A prepared image is not an authenticated boot or permission to execute it.
use crate::{
    Result, apple_device_tree::DeviceTree, boot_args, kernel_collection::KernelCollection,
    trust_cache,
};
use alloc::{format, vec::Vec};
use stela_contracts::{refuse, require};

/// Immediately above the end of the VMA2 arm-io aperture.
pub const BASE: u64 = 0x8000_0000;
/// XNU's initial L2 blocks cover 32 MiB at a time (16 KiB granule).
pub const BLOCK: u64 = 32 << 20;
const PAGE: u64 = 16384;
const MAX_IMAGE: u64 = 128 << 20;

pub struct Prepared {
    /// Contiguous initial contents starting at load. Remaining RAM is untouched.
    pub image: Vec<u8>,
    pub load: u64,
    pub kernel_pa: u64,
    pub pc: u64,
    pub x0: u64,
}

fn end(start: u64, size: u64, limit: u64) -> Result<u64> {
    let next = start
        .checked_add(size)
        .and_then(|v| v.checked_next_multiple_of(PAGE))
        .ok_or(refuse!("VMA2 region overflow"))?;
    require!(
        size > 0 && start.is_multiple_of(PAGE) && next <= limit,
        "invalid VMA2 boot region"
    );
    Ok(next)
}

fn region(start: u64, size: u64) -> Vec<u8> {
    [start.to_le_bytes(), size.to_le_bytes()].concat()
}

pub fn prepare(tree: &[u8], kernel: &[u8], trust: &[u8], ram: u64, cpus: u32) -> Result<Prepared> {
    require!(
        ram.is_multiple_of(PAGE) && (1..=32).contains(&cpus),
        "invalid VMA2 RAM or CPU count"
    );
    let limit = BASE.checked_add(ram).ok_or(refuse!("VMA2 RAM overflow"))?;
    let mut dt = DeviceTree::parse(tree)?;
    require!(
        dt.property("/", "model").and_then(|p| p.as_str()) == Some("VirtualMac2,1")
            && dt.property("/arm-io", "ranges").is_some_and(|p| p.value
                == [
                    0u64.to_le_bytes(),
                    0x10000000u64.to_le_bytes(),
                    0x70000000u64.to_le_bytes()
                ]
                .concat())
            && dt.property("/memory", "reg").and_then(|p| p.as_u64()) == Some(0),
        "unsupported VMA2 layout"
    );
    let nodes = &mut dt
        .node_mut("/cpus")
        .ok_or(refuse!("missing VMA2 CPUs"))?
        .children;
    nodes.retain(|n| {
        n.property("reg")
            .and_then(|p| p.as_u32())
            .is_some_and(|i| i < cpus)
    });
    require!(
        nodes.len() == cpus as usize
            && (0..cpus).all(|i| nodes
                .iter()
                .any(|n| n.property("reg").and_then(|p| p.as_u32()) == Some(i))),
        "incomplete VMA2 CPU topology"
    );
    dt.set_property("/memory", "reg", region(BASE, ram))?;
    dt.set_property("/chosen", "dram-base", BASE.to_le_bytes().to_vec())?;
    dt.set_property("/chosen", "dram-size", ram.to_le_bytes().to_vec())?;
    for (key, value) in [("chip-id", 0xfe00u32), ("board-id", 0x20)] {
        require!(
            dt.property("/chosen", key).and_then(|p| p.as_u32()) == Some(0),
            "unexpected VMA2 identity"
        );
        dt.set_property("/chosen", key, value.to_le_bytes().to_vec())?;
    }
    let kc = KernelCollection::parse(kernel)?;
    require!(
        kc.fileset_entry("com.apple.driver.AppleVirtualPlatform")
            .is_some()
            && kc.fileset_entry("com.apple.driver.AppleVirtIO").is_some()
            && kc.image_bytes() <= MAX_IMAGE,
        "expected VMA2 boot collection"
    );
    let entry = kc.entry()?.pc;
    require!(
        kc.segment_containing(entry)
            .is_some_and(|s| s.initial_protection & 4 != 0 && entry - s.vm_address < s.file_size),
        "invalid VMA2 entry"
    );
    // The high length bit denotes a firmware substitution recipe. XNU
    // consumes plain lengths. Omit unprovided values as physical boot does.
    fn remove_recipes(node: &mut crate::apple_device_tree::Node) {
        node.properties.retain(|p| !p.placeholder);
        for child in &mut node.children {
            remove_recipes(child);
        }
    }
    remove_recipes(&mut dt.root);
    // Raw VMA2 has no persistent NOR handoff. Supply a fresh CHRP
    // snapshot for IONVRAM without touching the installed VM's banks.
    use stela_soc_data::nor::nvram;
    dt.set_property("/chosen", "nvram-proxy-data", nvram::empty_bank())?;
    for (name, value) in [
        ("nvram-bank-size", nvram::BANK_SIZE as u32),
        ("nvram-bank-count", nvram::BANK_COUNT),
        ("nvram-current-bank", nvram::CURRENT_BANK),
    ] {
        dt.set_property("/chosen", name, value.to_le_bytes().to_vec())?;
    }
    let cache = trust_cache::compose(&[trust])?;
    let virt = kc.vm_base & !(BLOCK - 1);
    let kernel_pa = BASE + (kc.vm_base - virt);
    // On VMA2 only the trust cache is mapped below segLOWEST. Keep
    // the device tree with the boot arguments above the collection.
    // Preserve the kernel's offset in its initial translation block.
    let len = dt.encoded_bytes();
    let tc = kernel_pa
        .checked_sub(end(0, cache.len() as u64, limit)?)
        .ok_or(refuse!("VMA2 trust cache underflow"))?;
    let load = tc;
    require!(load >= BASE, "VMA2 metadata does not fit before kernel");
    let adt = end(kernel_pa, kc.image_bytes(), limit)?;
    let x0 = end(adt, len as u64, limit)?;
    // The progress renderer also runs with serial output. Back its boot
    // surface with real, zeroed pages outside the protected collection.
    let surface = end(x0, boot_args::BYTES as u64, limit)?;
    let video = boot_args::Video {
        base: surface,
        display: 1,
        row_bytes: 4096,
        width: 1024,
        height: 768,
        depth: 32,
    };
    let top = end(surface, video.row_bytes * video.height, limit)?;
    require!(
        top - BASE <= MAX_IMAGE && kc.vm_base.checked_add(ram).is_some(),
        "VMA2 image too large"
    );
    let map = dt
        .node_mut("/chosen/memory-map")
        .ok_or(refuse!("missing VMA2 memory map"))?;
    for (i, (key, start, size)) in [
        ("BootKC", kernel_pa, kc.image_bytes()),
        ("TrustCache", tc, cache.len() as u64),
        ("DeviceTree", adt, len as u64),
        ("BootArgs", x0, boot_args::BYTES as u64),
    ]
    .into_iter()
    .enumerate()
    {
        map.replace_property(&format!("MemoryMapReserved-{i}"), key, region(start, size))?;
    }
    let tree = dt.serialize();
    require!(tree.len() == len, "VMA2 memory map changed size");
    let args = boot_args::encode(&boot_args::BootArgs {
        revision: boot_args::REVISION,
        version: boot_args::VERSION,
        command_line: "-v serial=3".into(),
        phys_base: BASE,
        virt_base: virt,
        mem_size: ram,
        mem_size_actual: ram,
        top_of_kernel_data: top,
        video,
        device_tree: virt + (adt - BASE),
        device_tree_length: len as u32,
        ..Default::default()
    })?;
    let mut image = kc.memory_image(kernel)?;
    let mapped = image.len();
    let prefix = (kernel_pa - load) as usize;
    image.resize((top - load) as usize, 0);
    image.copy_within(..mapped, prefix);
    image[..prefix].fill(0);
    for (pa, data) in [
        (tc, cache.as_slice()),
        (adt, tree.as_slice()),
        (x0, args.as_slice()),
    ] {
        let off = (pa - load) as usize;
        image[off..off + data.len()].copy_from_slice(data);
    }
    Ok(Prepared {
        image,
        load,
        kernel_pa,
        pc: kernel_pa + kc.entry_offset()?,
        x0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn regions_check_padding_and_overflow() {
        assert_eq!(end(BASE, 1, BASE + PAGE).unwrap(), BASE + PAGE);
        assert!(end(BASE, 1, BASE + PAGE - 1).is_err());
        assert!(end(BASE, 0, BASE).is_err());
        assert!(end(BASE, u64::MAX, u64::MAX).is_err());
        assert!(end(BASE + 1, PAGE, BASE + 2 * PAGE).is_err());
    }
}
