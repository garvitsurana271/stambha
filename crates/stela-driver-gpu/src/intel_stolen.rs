//! The graphics memory the firmware reserves for an integrated Intel GPU
//! ("stolen memory"), found as Linux's x86 early quirks find it before any
//! driver runs (`arch/x86/kernel/early-quirks.c`, `intel_graphics_stolen`):
//! the size from the GMCH control register and the base from the GPU's
//! configuration, by the method that file's `intel_early_ids` names for the
//! device. i915, and xe on Tiger Lake to Raptor Lake, read the result as
//! `intel_graphics_stolen_res`; Stela's arch runs no early quirks, so the
//! boot computes it here from the same registers. The build reads
//! `intel_early_ids` (`build.rs`), so the device to method map is Linux's
//! own.
//!
//! Meteor Lake and Arrow Lake take theirs from the GPU's registers, and i915
//! maps it at its own physical addresses, not through a BAR ([`direct`]).

include!(concat!(env!("OUT_DIR"), "/intel_stolen.rs"));

/// A read of 32 bits of the GPU's configuration at a dword-aligned offset.
pub type Read<'a> = &'a mut dyn FnMut(u16) -> Option<u32>;

/// What a read of the registers found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stolen {
    pub base: u64,
    pub size: u64,
}

/// Why no stolen memory is reported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Absent {
    /// Linux's early quirks name no method for the device, or one of
    /// graphics the boot hands no driver (before Skylake).
    NoMethod,
    /// A register could not be read.
    Unreadable(u16),
    /// The size or the base read as zero: none is reserved.
    None,
}

const MB: u64 = 1024 * 1024;

/// Configuration registers of the GPU, `include/drm/intel/i915_drm.h`.
const SNB_GMCH_CTRL: u16 = 0x50;
const INTEL_BSM: u16 = 0x5c;
const INTEL_GEN11_BSM_DW0: u16 = 0xc0;
const INTEL_GEN11_BSM_DW1: u16 = 0xc4;
const INTEL_BSM_MASK: u32 = 0xfff0_0000;

/// The stolen memory of the device whose early-quirk method is `method`
/// (the `*_early_ops` name without the suffix), read through `read`: the
/// three methods of the graphics the boot hands a driver, Haswell's (`gen6`,
/// which Sandy Bridge and Ivy Bridge share), Skylake's (`gen9`) and Ice
/// Lake's (`gen11`, which Tiger Lake to Raptor Lake share). All take the
/// size from the GMCH control register and the base from a BSM register:
/// `gen6_stolen_size` reads GMS from bits 7:3 of its low byte (32 MiB
/// steps), `gen8_stolen_size` reads bits 15:8 (32 MiB steps below 0xf0,
/// 4 MiB steps above), while the base is the 32-bit BSM on gen6 and gen9
/// (`gen3_stolen_base`) and the 64-bit one from gen11 on
/// (`gen11_stolen_base`).
pub fn find(method: &str, read: Read) -> Result<Stolen, Absent> {
    let wide = match method {
        "gen6" | "gen9" => false,
        "gen11" => true,
        _ => return Err(Absent::NoMethod),
    };
    let mut dword = |offset: u16| read(offset).ok_or(Absent::Unreadable(offset));
    let control = dword(SNB_GMCH_CTRL)?;
    let size = match method {
        // SNB_GMCH_GMS_SHIFT 3, SNB_GMCH_GMS_MASK 0x1f (`i915_drm.h`).
        "gen6" => u64::from((control >> 3) & 0x1f) * 32 * MB,
        _ => {
            // GMS, bits 15:8 of the control word.
            let gms = u64::from((control >> 8) & 0xff);
            if gms < 0xf0 {
                gms * 32 * MB
            } else {
                (gms - 0xf0) * 4 * MB + 4 * MB
            }
        }
    };
    let base = if wide {
        u64::from(dword(INTEL_GEN11_BSM_DW0)? & INTEL_BSM_MASK)
            | u64::from(dword(INTEL_GEN11_BSM_DW1)?) << 32
    } else {
        u64::from(dword(INTEL_BSM)? & INTEL_BSM_MASK)
    };
    if size == 0 || base == 0 {
        return Err(Absent::None);
    }
    Ok(Stolen { base, size })
}

/// The early-quirk method Linux names for `device`, from `intel_early_ids`.
pub fn method(device: u16) -> Option<&'static str> {
    STOLEN
        .binary_search_by_key(&device, |(id, _)| *id)
        .ok()
        .map(|index| STOLEN[index].1)
}

/// Registers of Meteor Lake's and Arrow Lake's graphics memory, by their
/// offsets in BAR 0 (`i915_reg.h`).
const GGC: usize = 0x10_8040;
const GEN6_DSMBASE: usize = 0x10_80c0;
const GEN6_GSMBASE: usize = 0x10_8100;
const MTL_PCODE_STOLEN_ACCESS: usize = 0x13_8914;
const STOLEN_ACCESS_ALLOWED: u32 = 1;

/// The graphics memory i915 maps at its own physical addresses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Direct {
    /// The GGTT's page table (GSM).
    pub table: Stolen,
    /// The stolen memory (DSM), where its size is one i915 takes.
    pub stolen: Option<Stolen>,
}

/// Why i915 maps no graphics memory directly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotDirect {
    /// A register could not be read.
    Unreadable(usize),
    /// The firmware did not open the memory to the processor: the access
    /// register reads this, and i915 goes through the BARs.
    Closed(u32),
    /// The page table's size or base reads as zero.
    NoTable,
}

/// What i915 maps directly on Meteor Lake and Arrow Lake, read through
/// `read` (32 bits at an offset of BAR 0) as i915 reads it. Access through
/// the BARs can hang these GPUs, so where the firmware opened the memory
/// `ggtt_probe_common` maps the GGTT's page table at GSMBASE and
/// `i915_gem_stolen_lmem_setup` the stolen memory at DSMBASE
/// (`i915_direct_stolen_access`, Wa_22018444074).
pub fn direct(read: &mut dyn FnMut(usize) -> Option<u32>) -> Result<Direct, NotDirect> {
    let mut dword = |offset: usize| read(offset).ok_or(NotDirect::Unreadable(offset));
    let access = dword(MTL_PCODE_STOLEN_ACCESS)?;
    if access != STOLEN_ACCESS_ALLOWED {
        return Err(NotDirect::Closed(access));
    }
    let control = dword(GGC)?;
    // `GEN11_BDSM_MASK`: bits 63:20.
    let mut base = |offset: usize| -> Result<u64, NotDirect> {
        Ok(u64::from(dword(offset)? & INTEL_BSM_MASK) | u64::from(dword(offset + 4)?) << 32)
    };
    // GGMS, bits 7:6 (`gen8_get_total_gtt_size`): 3, 8 MiB, on these GPUs.
    let ggms = control >> 6 & 3;
    let table = Stolen {
        base: base(GEN6_GSMBASE)?,
        size: if ggms == 0 { 0 } else { MB << ggms },
    };
    if table.base == 0 || table.size == 0 {
        return Err(NotDirect::NoTable);
    }
    // GMS, bits 15:8 (`mtl_get_gms_size`, which also requires GGMS 3).
    let size = match u64::from(control >> 8 & 0xff) {
        _ if ggms != 3 => 0,
        gms @ 0..=4 => gms * 32 * MB,
        gms @ 0xf0..=0xfe => (gms - 0xf0 + 1) * 4 * MB,
        _ => 0,
    };
    let stolen = Stolen {
        base: base(GEN6_DSMBASE)?,
        size,
    };
    Ok(Direct {
        table,
        stolen: (stolen.base != 0 && stolen.size != 0).then_some(stolen),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;

    /// The GPU's configuration space, by byte.
    fn space(bytes: &[(u16, u8)]) -> impl FnMut(u16) -> Option<u32> {
        let map = bytes.iter().copied().collect::<BTreeMap<_, _>>();
        move |offset| {
            assert_eq!(offset & 3, 0);
            let byte = |at: u16| map.get(&(offset + at)).copied().unwrap_or(0);
            Some(u32::from_le_bytes([byte(0), byte(1), byte(2), byte(3)]))
        }
    }

    #[test]
    fn methods_are_linuxs_by_device() {
        assert!(STOLEN.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for (device, expected) in [
            (0x0416, "gen6"),
            (0x0a16, "gen6"),
            (0x1916, "gen9"),
            (0x5a85, "gen9"),
            (0x3185, "gen9"),
            (0x3e92, "gen9"),
            (0x9b41, "gen9"),
            (0x8a56, "gen11"),
            (0x4571, "gen11"),
            (0x4e71, "gen11"),
            (0x9a49, "gen11"),
            (0xa7a0, "gen11"),
        ] {
            assert_eq!(method(device), Some(expected), "{device:04x}");
        }
        // Meteor Lake and later find theirs through BAR 2.
        assert_eq!(method(0x7d55), None);
    }

    #[cfg(feature = "i915-port")]
    #[test]
    fn every_device_i915_is_handed_has_a_method_read_here() {
        for &(device, ..) in crate::i915::DEVICES {
            // A discrete GPU's stolen memory is in its own memory, and from
            // Meteor Lake on an integrated one's is behind BAR 2: i915 finds
            // both itself.
            let own = |platform: &crate::i915::Platform| {
                platform.discrete || platform.name == "METEORLAKE"
            };
            if crate::i915::handed(device).is_some_and(|platform| !own(&platform)) {
                assert!(
                    matches!(method(device), Some("gen6" | "gen9" | "gen11")),
                    "{device:04x}"
                );
            }
        }
    }

    #[test]
    fn skylake_takes_gms_in_32_mib_steps_and_the_bsm() {
        // GMS 2 (64 MiB) in bits 15:8, BSM 0x7b80_0001 masked to 1 MiB.
        let mut read = space(&[(0x51, 2), (0x5c, 0x01), (0x5e, 0x80), (0x5f, 0x7b)]);
        assert_eq!(
            find("gen9", &mut read),
            Ok(Stolen {
                base: 0x7b80_0000,
                size: 64 * MB
            })
        );
        // GMS 0xf1: 4 MiB steps from 4 MiB.
        let mut small = space(&[(0x51, 0xf1), (0x5f, 0x7b)]);
        assert_eq!(find("gen9", &mut small).unwrap().size, 8 * MB);
    }

    #[test]
    fn haswell_takes_gms_in_32_mib_steps_from_bits_7_to_3() {
        // GMS 2 in bits 7:3 of the control word's low byte (0x10), BSM
        // 0x7b80_0001 masked to 1 MiB.
        let mut read = space(&[(0x50, 0x10), (0x5c, 0x01), (0x5e, 0x80), (0x5f, 0x7b)]);
        assert_eq!(
            find("gen6", &mut read),
            Ok(Stolen {
                base: 0x7b80_0000,
                size: 64 * MB
            })
        );
    }

    #[test]
    fn gen11_reads_a_64_bit_base() {
        let mut read = space(&[(0x51, 1), (0xc2, 0x40), (0xc3, 0x8f), (0xc4, 0x01)]);
        assert_eq!(
            find("gen11", &mut read),
            Ok(Stolen {
                base: 0x1_8f40_0000,
                size: 32 * MB
            })
        );
    }

    /// Arrow Lake's registers (8086:7d51) with the firmware's screen at the
    /// start of the stolen memory, 0x7080_0000, 8 MiB above the page table.
    fn arrow_lake(offset: usize) -> Option<u32> {
        Some(match offset {
            0x13_8914 => 1,
            // GMS 2 (64 MiB), GGMS 3 (8 MiB).
            0x10_8040 => 0x02c1,
            0x10_8100 => 0x7000_0001,
            0x10_80c0 => 0x7080_0001,
            0x10_8104 | 0x10_80c4 => 0,
            _ => panic!("{offset:#x}"),
        })
    }

    #[test]
    fn meteor_lake_maps_its_page_table_and_stolen_memory_directly() {
        assert_eq!(
            direct(&mut arrow_lake),
            Ok(Direct {
                table: Stolen {
                    base: 0x7000_0000,
                    size: 8 * MB
                },
                stolen: Some(Stolen {
                    base: 0x7080_0000,
                    size: 64 * MB
                }),
            })
        );
        // A size i915 refuses leaves the page table alone; 4 MiB steps from
        // 0xf0, and bases above 4 GiB.
        let mut unknown = |at| {
            if at == GGC {
                Some(0x05c0)
            } else {
                arrow_lake(at)
            }
        };
        assert_eq!(direct(&mut unknown).unwrap().stolen, None);
        let mut high = |at| match at {
            GGC => Some(0xf1c0),
            0x10_8104 | 0x10_80c4 => Some(1),
            _ => arrow_lake(at),
        };
        let high = direct(&mut high).unwrap();
        assert_eq!(high.table.base, 0x1_7000_0000);
        assert_eq!(
            high.stolen,
            Some(Stolen {
                base: 0x1_7080_0000,
                size: 8 * MB
            })
        );
    }

    #[test]
    fn meteor_lake_goes_through_the_bars_where_firmware_kept_the_memory_closed() {
        for closed in [0, 2, u32::MAX] {
            let mut read = |at| {
                assert_eq!(at, MTL_PCODE_STOLEN_ACCESS);
                Some(closed)
            };
            assert_eq!(direct(&mut read), Err(NotDirect::Closed(closed)));
        }
        assert_eq!(
            direct(&mut |_| None),
            Err(NotDirect::Unreadable(MTL_PCODE_STOLEN_ACCESS))
        );
        let mut none = |at| if at == GGC { Some(0) } else { arrow_lake(at) };
        assert_eq!(direct(&mut none), Err(NotDirect::NoTable));
    }

    #[test]
    fn nothing_reserved_unread_or_of_another_method_is_said() {
        let mut read = space(&[]);
        assert_eq!(find("gen9", &mut read), Err(Absent::None));
        let mut none = |_: u16| None;
        assert_eq!(find("gen9", &mut none), Err(Absent::Unreadable(0x50)));
        // Broadwell's method, whose graphics the boot does not hand i915,
        // and a name Linux does not have. Haswell's gen6 is handed to i915.
        for method in ["gen8", "gen12"] {
            assert_eq!(find(method, &mut space(&[])), Err(Absent::NoMethod));
        }
    }
}
