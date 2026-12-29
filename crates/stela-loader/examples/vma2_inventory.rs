//! Read-only comparison of J473 and VirtualMac boot inputs in one local IPSW.
//! Checks member consistency with the enclosed manifest, not Apple signatures.
//! No bundle is emitted and no guest code runs.
use plist::Value;
use sha2::{Digest, Sha384};
use std::{
    fs::File,
    io::{self, Cursor, Read, Seek, SeekFrom},
};
use stela_formats::payload::{MemberRead, ReadAt, zip::Archive};
use stela_loader::{
    apple_device_tree::DeviceTree, im4p, kernel_collection::KernelCollection, trust_cache,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
struct Disk(File, u64);
impl ReadAt for Disk {
    type Error = io::Error;
    fn len(&self) -> u64 {
        self.1
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.seek(SeekFrom::Start(offset))?;
        self.0.read_exact(buf)
    }
}
struct Ipsw(Archive, Disk);
impl Ipsw {
    fn read(&mut self, name: &str, limit: u64) -> Result<Vec<u8>> {
        let entry = self.0.find(name).ok_or_else(|| format!("missing {name}"))?;
        if entry.bytes == 0 || entry.bytes > limit {
            return Err(format!("invalid size for {name}").into());
        }
        let mut reader = self
            .0
            .open_member(&mut self.1, entry)
            .map_err(|e| e.to_string())?;
        let mut out = vec![0; usize::try_from(entry.bytes)?];
        let mut n = 0;
        while n < out.len() {
            let count = reader.read(&mut out[n..]).map_err(|e| e.to_string())?;
            if count == 0 {
                return Err(format!("short read of {name}").into());
            }
            n += count;
        }
        if reader.read(&mut [0]).map_err(|e| e.to_string())? != 0 {
            return Err("excess member bytes".into());
        }
        Ok(out)
    }
    fn component(&mut self, manifest: &Value, key: &str, kind: &str) -> Result<Vec<u8>> {
        let item = field(manifest, key)?;
        let path = string(field(item, "Info")?, "Path")?;
        let digest = field(item, "Digest")?.as_data().ok_or("missing digest")?;
        let bytes = self.read(path, 128 << 20)?;
        if Sha384::digest(&bytes)[..] != *digest {
            return Err(format!("manifest digest mismatch for {key}").into());
        }
        let (payload, receipt) = im4p::decode_owned(bytes, 256 << 20)?;
        if receipt.payload_type != kind {
            return Err(format!("unexpected payload type for {key}").into());
        }
        Ok(payload)
    }
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a Value> {
    v.as_dictionary()
        .and_then(|d| d.get(key))
        .ok_or_else(|| format!("missing {key}").into())
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    field(v, key)?
        .as_string()
        .ok_or_else(|| format!("invalid {key}").into())
}

fn pci_window(tree: &[u8]) -> Option<std::ops::Range<u64>> {
    let io = stela_contracts::adt::Node::root_exact(tree)?.child("arm-io")?;
    let pci = io.child("pcie")?;
    if !pci.compatible("pcie,vmapple1") || pci.property("ranges")?.len() != 28 {
        return None;
    }
    let cells = pci.cells32("ranges")?;
    let [0x02000000, _, _, lo, hi, size, size_hi] = cells[..] else {
        return None;
    };
    let bytes = u64::from(size) | (u64::from(size_hi) << 32);
    let start = io.translate_range(u64::from(lo) | (u64::from(hi) << 32), bytes)?;
    Some(start..start.checked_add(bytes)?)
}

fn inspect(ipsw: &mut Ipsw, id: &Value) -> Result<()> {
    let manifest = field(id, "Manifest")?;
    let chip = string(id, "ApChipID")?;
    let class = string(field(id, "Info")?, "DeviceClass")?;
    println!("{class} chip={chip} board={}", string(id, "ApBoardID")?);
    for role in [
        "Ap,SecurePageTableMonitor",
        "Ap,TrustedExecutionMonitor",
        "Ap,RestoreSecurePageTableMonitor",
        "Ap,RestoreTrustedExecutionMonitor",
        "SEP",
    ] {
        println!("  {role} present={}", field(manifest, role).is_ok());
    }
    let tree = ipsw.component(manifest, "DeviceTree", "dtre")?;
    let dt = DeviceTree::parse(&tree)?;
    let model = dt
        .property("/", "model")
        .and_then(|p| p.as_str())
        .ok_or("missing model")?;
    let chip = u32::from_str_radix(chip.trim_start_matches("0x"), 16)?;
    let dram = stela_soc_data::board::board_dram_base(&tree, chip);
    println!("  model={model} dram={dram:?}");
    if class == "vma2macosap" {
        // Comparison only. Never assign QEMU's RAM base to the guest.
        // https://github.com/qemu/qemu/blob/master/hw/vmapple/vmapple.c
        let window = pci_window(&tree).ok_or("unexpected VMA2 PCI ranges")?;
        let ram = 0x7000_0000;
        println!(
            "  memory.reg={:?} pci={window:#x?} overlap_with_qemu_ram_bytes={}",
            dt.property("/memory", "reg").and_then(|p| p.as_u64()),
            window.end.saturating_sub(window.start.max(ram))
        );
    }
    let trust = ipsw.component(manifest, "StaticTrustCache", "trst")?;
    println!(
        "  static trust entries={}",
        trust_cache::inspect_module(&trust)?.entries
    );
    let bytes = ipsw.component(manifest, "KernelCache", "krnl")?;
    if class == "vma2macosap" {
        use stela_loader::{boot_args, vma2};
        assert!(vma2::prepare(&tree, &bytes, &trust, 64 << 20, 8).is_err());
        assert!(vma2::prepare(&tree, &bytes, &trust, 8 << 30, 33).is_err());
        let boot = vma2::prepare(&tree, &bytes, &trust, 8 << 30, 8)?;
        let off = (boot.x0 - boot.load) as usize;
        let args = boot_args::decode(&boot.image[off..off + boot_args::BYTES])?;
        let adt = (args.device_tree - args.virt_base + args.phys_base - boot.load) as usize;
        let kc_start = KernelCollection::parse(&bytes)?.vm_base;
        assert_eq!(boot.kernel_pa % vma2::BLOCK, kc_start % vma2::BLOCK);
        assert_eq!(args.virt_base + (boot.kernel_pa - args.phys_base), kc_start);
        let staged = DeviceTree::parse(&boot.image[adt..adt + args.device_tree_length as usize])?;
        assert_eq!(staged.node("/cpus").unwrap().children.len(), 8);
        let bank = staged.property("/chosen", "nvram-proxy-data").unwrap();
        assert_eq!(bank.value, stela_soc_data::nor::nvram::empty_bank());
        assert_eq!(
            staged.property("/chosen", "nvram-bank-size").unwrap().as_u32(),
            Some(bank.value.len() as u32)
        );
        assert_eq!(args.phys_base, vma2::BASE);
        for (name, expected) in [("dram-base", args.phys_base), ("dram-size", args.mem_size)] {
            assert_eq!(
                staged.property("/chosen", name).and_then(|p| p.as_u64()),
                Some(expected)
            );
        }
        for (name, len) in [("random-seed", 256), ("cl4-entropy", 192)] {
            let slot = staged.locate("/chosen", name)?;
            assert_eq!(slot.value_bytes, len);
            assert!(slot.value_offset + len <= args.device_tree_length as usize);
            let offset = adt + slot.value_offset;
            assert!(boot.image[offset..offset + len].iter().all(|&b| b == 0));
        }
        assert_eq!(args.mem_size_actual, args.mem_size);
        let map = staged.node("/chosen/memory-map").unwrap();
        for (key, address) in [
            ("BootKC", boot.kernel_pa),
            ("BootArgs", boot.x0),
            ("DeviceTree", boot.load + adt as u64),
        ] {
            assert_eq!(map.property(key).unwrap().value[..8], address.to_le_bytes());
        }
        let tc = &map.property("TrustCache").unwrap().value;
        let pa = u64::from_le_bytes(tc[..8].try_into()?);
        let start = (pa - boot.load) as usize;
        let header = &boot.image[start..start + 8];
        assert_eq!(u32::from_le_bytes(header[..4].try_into()?), 1);
        let module = start + u32::from_le_bytes(header[4..].try_into()?) as usize;
        assert_eq!(start, 0);
        assert!(boot.load + adt as u64 >= boot.kernel_pa + KernelCollection::parse(&bytes)?.image_bytes());
        assert!(adt + args.device_tree_length as usize <= off);
        assert!(module >= start + 8 && module + trust.len() <= (boot.kernel_pa - boot.load) as usize);
        assert!(boot.image[module..module + trust.len()] == trust);
        // Optional single-PE execution image for the hosted firmware's raw
        // boot path. Only write a new file, after the manifest checks above.
        if let Some(path) = std::env::args_os().nth(2) {
            use std::io::Write;
            let raw = vma2::prepare(&tree, &bytes, &trust, 8 << 30, 1)?;
            let mut file = File::options().create_new(true).write(true).open(path)?;
            file.write_all(&raw.image)?;
            file.sync_all()?;
            println!(
                "VMA2 raw --dram-base {:#x} --load {:#x} --entry {:#x} --x0 {:#x}",
                vma2::BASE,
                raw.load,
                raw.pc,
                raw.x0
            );
        }
        assert_eq!(args.mem_size, 8 << 30);
        assert!(args.video.base >= boot.x0 + boot_args::BYTES as u64);
        assert_eq!(args.video.width * 4, args.video.row_bytes);
        assert_eq!(args.video.base + args.video.height * args.video.row_bytes, args.top_of_kernel_data);
        assert!(boot.image[(args.video.base - boot.load) as usize..].iter().all(|&b| b == 0));
        assert_eq!(
            args.top_of_kernel_data,
            boot.load + boot.image.len() as u64
        );
        println!(
            "  staged pc={:#x} x0={:#x} ram={}",
            boot.pc, boot.x0, args.mem_size
        );
    }
    let kc = KernelCollection::parse(&bytes)?;
    let entry = kc.entry_offset()?;
    if kc.image_bytes() > 512 << 20 {
        return Err("kernel image exceeds inspection limit".into());
    }
    let image = kc.memory_image(&bytes)?;
    let entry_segment = kc
        .segment_containing(kc.entry()?.pc)
        .ok_or("unmapped kernel entry")?;
    if entry_segment.initial_protection & 4 == 0 || entry >= image.len() as u64 {
        return Err("kernel entry not executable".into());
    }
    println!(
        "  BootKC mapped={} entry_segment={} fileset={}",
        image.len(),
        entry_segment.name,
        kc.fileset_entries.len()
    );
    for name in [
        "com.apple.kernel",
        "com.apple.driver.AppleT8112PCIe",
        "com.apple.driver.AppleVirtIO",
        "com.apple.driver.AppleVirtualPlatform",
        "com.apple.iokit.AppleVirtIOStorage",
    ] {
        println!("  {name} present={}", kc.fileset_entry(name).is_some());
    }
    Ok(())
}
fn main() -> Result<()> {
    let file = File::open(std::env::args_os().nth(1).ok_or("expected an IPSW path")?)?;
    let size = file.metadata()?.len();
    let mut disk = Disk(file, size);
    let mut ipsw = Ipsw(Archive::open(&mut disk).map_err(|e| e.to_string())?, disk);
    let build = Value::from_reader(Cursor::new(ipsw.read("BuildManifest.plist", 64 << 20)?))?;
    println!("build={}", string(&build, "ProductBuildVersion")?);
    let ids = field(&build, "BuildIdentities")?
        .as_array()
        .ok_or("invalid identities")?;
    let select = |class: &str| -> Result<&Value> {
        let mut candidates = ids.iter().filter(|id| {
            field(id, "Info").is_ok_and(|info| {
                string(info, "DeviceClass").ok() == Some(class)
                    && string(info, "RestoreBehavior").ok() == Some("Erase")
                    && string(info, "Variant").ok() == Some("Customer Erase Install (IPSW)")
            })
        });
        let id = candidates
            .next()
            .ok_or_else(|| format!("missing erase identity for {class}"))?;
        if candidates.next().is_some() {
            return Err(format!("ambiguous erase identity for {class}").into());
        }
        Ok(id)
    };
    let j473 = select("j473ap")?;
    let vma2 = select("vma2macosap")?;
    for role in [
        "OS",
        "SystemVolume",
        "StaticTrustCache",
        "RestoreRamDisk",
        "BaseSystem",
        "DeviceTree",
        "KernelCache",
    ] {
        let a = field(field(j473, "Manifest")?, role)?;
        let b = field(field(vma2, "Manifest")?, role)?;
        let same_path = string(field(a, "Info")?, "Path")? == string(field(b, "Info")?, "Path")?;
        let da = field(a, "Digest")?.as_data().ok_or("missing J473 digest")?;
        let db = field(b, "Digest")?.as_data().ok_or("missing VMA2 digest")?;
        println!(
            "{role} same_manifest_path_and_digest={}",
            same_path && !da.is_empty() && da == db
        );
    }
    for id in [j473, vma2] {
        inspect(&mut ipsw, id)?;
    }
    Ok(())
}
