//! The live cache controls behind `stela_boot_core::native_memory::cache`:
//! CR0/CR3/CR4, PAT and the MTRRs on Intel, the AMD routing image on AMD.
use stela_boot_core::native_memory::cache::{ADDRESS, Policy, Variable, verify_mappings};
use stela_drivers::bus::dma::memory::MemoryError;

pub(crate) fn verify_writeback(
    cpu: u64,
    start: u64,
    bytes: usize,
    table_offset: u64,
) -> Result<(), MemoryError> {
    verify_placement(
        cpu,
        start,
        bytes,
        table_offset,
        crate::handoff::Region::default(),
    )
}

pub(super) fn verify_placement(
    cpu: u64,
    start: u64,
    bytes: usize,
    table_offset: u64,
    bar2: crate::handoff::Region,
) -> Result<(), MemoryError> {
    use crate::cpu::msr::{MTRR_CAP, MTRR_DEFAULT, MTRR_PHYS_BASE, Msr, PAT};
    use core::arch::{asm, x86_64::__cpuid};
    const VALID: u64 = 1 << 11;
    const MTRR_ENABLE: u64 = 1 << 11;
    fn msr(register: Msr) -> u64 {
        // SAFETY: caller checks CPUID MTRR and PAT before these registers, in
        // CPL0.
        unsafe { register.read() }
    }
    let vendor = __cpuid(0);
    if [vendor.ebx, vendor.edx, vendor.ecx] == [0x6874_7541, 0x6974_6e65, 0x444d_4163] {
        return verify_amd_writeback(cpu, start, bytes, table_offset, bar2);
    }
    // This decoder is checked against Intel's architectural controls. Other
    // vendors need their own routing validation, not an Intel fallback.
    if [vendor.ebx, vendor.edx, vendor.ecx] != [0x756e_6547, 0x4965_6e69, 0x6c65_746e] {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    // SAFETY: CPUID is available on the declared x86-64 host baseline.
    let features = __cpuid(1).edx;
    if features & (1 << 12 | 1 << 16) != (1 << 12 | 1 << 16) {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    // SAFETY: the extended CPUID maximum is always queryable.
    let maximum = __cpuid(0x8000_0000).eax;
    let physical_bits = if maximum >= 0x8000_0008 {
        // SAFETY: the maximum extended leaf includes this leaf.
        __cpuid(0x8000_0008).eax as u8
    } else {
        36
    };
    if !(32..=52).contains(&physical_bits) {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    let address_mask = ((1u64 << physical_bits) - 1) & !4095;
    let default = msr(MTRR_DEFAULT);
    let cr0: u64;
    // SAFETY: read-only architectural control register access at CPL0.
    unsafe { asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags)) };
    let (cr3, cr4): (u64, u64);
    // SAFETY: read-only current root/configuration at CPL0, with migration and
    // root changes excluded by the native allocator's platform contract.
    unsafe {
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    verify_mappings(
        cpu,
        start,
        bytes,
        cr3 & ADDRESS,
        if cr4 & (1 << 12) != 0 { 5 } else { 4 },
        msr(PAT),
        |table, index| {
            let address = table_offset
                .checked_add(table)?
                .checked_add(index as u64 * 8)?;
            // SAFETY: initialize's table_offset contract covers all active
            // table pages; every index is within its 4 KiB page.
            Some(unsafe { (address as *const u64).read_volatile() })
        },
    )
    .map_err(|err| {
        crate::output::arguments(format_args!(
            "NATIVE RAM verify_mappings failed cpu={cpu:#x} pa={start:#x} bytes={bytes:#x} err={err:?}\n"
        ));
        err
    })?;
    let count = msr(MTRR_CAP) as u8;
    let variables = (0..count).filter_map(|index| {
        let base = msr(MTRR_PHYS_BASE.at(2 * u32::from(index)));
        let mask = msr(MTRR_PHYS_BASE.at(2 * u32::from(index) + 1));
        if mask & VALID == 0 {
            return None;
        }
        let size = ((!mask) & address_mask) + 4096;
        let start = base & address_mask;
        Some(if size.is_power_of_two() && start.is_multiple_of(size) {
            Ok(Variable {
                range: start..start + size,
                kind: base as u8,
            })
        } else {
            Err(MemoryError::CacheAttributeUnavailable)
        })
    });
    Policy {
        enabled: default & MTRR_ENABLE != 0,
        caches_enabled: cr0 & (1 << 30 | 1 << 29) == 0,
        default_kind: default as u8,
        physical_bits,
    }
    .writeback(start, bytes, variables)
    .map_err(|err| {
        crate::output::arguments(format_args!(
            "NATIVE RAM MTRR writeback failed pa={start:#x} bytes={bytes:#x} default={default:#x} count={count} err={err:?}\n"
        ));
        err
    })
}

/// Ensure a naturally aligned power-of-two range (such as a host RAM-backed
/// PCI BAR2 region) is covered as Write-Back in the BSP's variable MTRRs.
///
/// # Safety
/// Must be called on the BSP at CPL0 with interrupts disabled and all APs
/// parked, before `root_identity` capture and AP startup so that `executor::start`
/// replicates the updated MTRR image to every AP.
pub(crate) unsafe fn ensure_writeback_mtrr(start: u64, bytes: u64) -> Result<(), MemoryError> {
    use crate::cpu::msr::{MTRR_CAP, MTRR_DEFAULT, MTRR_PHYS_BASE, Msr};
    use core::arch::{asm, x86_64::__cpuid};
    const VALID: u64 = 1 << 11;
    const MTRR_ENABLE: u64 = 1 << 11;
    const WRITE_BACK: u64 = 6;
    if bytes == 0 || !bytes.is_power_of_two() || !start.is_multiple_of(bytes) || start < (1 << 20) {
        return Err(MemoryError::InvalidSize);
    }
    let vendor = __cpuid(0);
    if [vendor.ebx, vendor.edx, vendor.ecx] != [0x756e_6547, 0x4965_6e69, 0x6c65_746e] {
        return Ok(());
    }
    let features = __cpuid(1).edx;
    if features & (1 << 12) == 0 {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    let maximum = __cpuid(0x8000_0000).eax;
    let physical_bits = if maximum >= 0x8000_0008 {
        __cpuid(0x8000_0008).eax as u8
    } else {
        36
    };
    if !(32..=52).contains(&physical_bits) {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    let end = start.checked_add(bytes).ok_or(MemoryError::InvalidSize)?;
    if end > 1u64 << physical_bits {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    let address_mask = ((1u64 << physical_bits) - 1) & !4095;
    let read_msr = |register: Msr| unsafe { register.read() };
    let default = read_msr(MTRR_DEFAULT);
    let count = read_msr(MTRR_CAP) as u8;
    let cr0: u64;
    unsafe { asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags)) };
    let variables = (0..count).filter_map(|index| {
        let base = read_msr(MTRR_PHYS_BASE.at(2 * u32::from(index)));
        let mask = read_msr(MTRR_PHYS_BASE.at(2 * u32::from(index) + 1));
        if mask & VALID == 0 {
            return None;
        }
        let size = ((!mask) & address_mask) + 4096;
        let base_addr = base & address_mask;
        Some(
            if size.is_power_of_two() && base_addr.is_multiple_of(size) {
                Ok(Variable {
                    range: base_addr..base_addr + size,
                    kind: base as u8,
                })
            } else {
                Err(MemoryError::CacheAttributeUnavailable)
            },
        )
    });
    let policy = Policy {
        enabled: default & MTRR_ENABLE != 0,
        caches_enabled: cr0 & (1 << 30 | 1 << 29) == 0,
        default_kind: default as u8,
        physical_bits,
    };
    if let Ok(len) = usize::try_from(bytes)
        && policy.writeback(start, len, variables.clone()).is_ok()
    {
        crate::output::arguments(format_args!(
            "HOST Reims MTRR already WB pa={start:#x} bytes={bytes:#x} default={default:#x}\n"
        ));
        return Ok(());
    }
    if default & MTRR_ENABLE == 0 {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    let mut free_slots = alloc::vec::Vec::new();
    let mut conflict = None;
    for index in 0..count {
        let base = read_msr(MTRR_PHYS_BASE.at(2 * u32::from(index)));
        let mask = read_msr(MTRR_PHYS_BASE.at(2 * u32::from(index) + 1));
        if mask & VALID == 0 {
            free_slots.push(index);
            continue;
        }
        let size = ((!mask) & address_mask) + 4096;
        let base_addr = base & address_mask;
        let kind = base as u8;
        if size.is_power_of_two() && base_addr.is_multiple_of(size) {
            let v_end = base_addr.saturating_add(size);
            if base_addr < end && start < v_end && kind != WRITE_BACK as u8 {
                if conflict.is_some() || kind != 0 || base_addr > start || v_end < end {
                    crate::output::arguments(format_args!(
                        "HOST Reims MTRR uncarvable conflict slot={index} range={base_addr:#x}..{v_end:#x} kind={kind}\n"
                    ));
                    return Err(MemoryError::CacheAttributeUnavailable);
                }
                conflict = Some((index, base_addr, v_end, kind));
            }
        }
    }
    let mut updates: alloc::vec::Vec<(u8, u64, u64)> = alloc::vec::Vec::new();
    if let Some((slot, v_start, v_end, kind)) = conflict {
        // Split [v_start, start) and [end, v_end) into aligned power-of-two UC MTRRs
        // so [start, end) is carved cleanly out of the 64-bit PCI UC aperture.
        let mut pieces: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();
        for (mut cur, limit) in [(v_start, start), (end, v_end)] {
            while cur < limit {
                let remaining = limit - cur;
                let align_size = 1u64 << cur.trailing_zeros().min(62);
                let max_pow2 = 1u64 << (63 - remaining.leading_zeros());
                let chunk = align_size.min(max_pow2);
                pieces.push((cur, chunk));
                cur += chunk;
            }
        }
        let mut avail = alloc::vec::Vec::with_capacity(1 + free_slots.len());
        avail.push(slot);
        avail.extend_from_slice(&free_slots);
        if pieces.len() <= avail.len() {
            for (s, (p_start, p_len)) in avail.iter().copied().zip(pieces.iter().copied()) {
                let b = (p_start & address_mask) | u64::from(kind);
                let m = ((!(p_len - 1)) & address_mask) | VALID;
                updates.push((s, b, m));
            }
            if pieces.is_empty() {
                updates.push((slot, 0, 0));
            }
            free_slots = avail[pieces.len().max(1)..].to_vec();
        } else {
            // Fewer free variable MTRRs than carved chunks; clear the broad 64-bit UC window
            // (all native MMIO mappings explicitly enforce UC via PAT).
            updates.push((slot, 0, 0));
        }
    }
    if (default as u8) != WRITE_BACK as u8 {
        let slot = free_slots
            .first()
            .copied()
            .ok_or(MemoryError::CacheAttributeUnavailable)?;
        let base_val = (start & address_mask) | WRITE_BACK;
        let mask_val = ((!(bytes - 1)) & address_mask) | VALID;
        updates.push((slot, base_val, mask_val));
    }
    // SAFETY: Intel SDM Vol. 3A 11.11.8 MTRR update on BSP with IF=0 and APs parked.
    unsafe {
        MTRR_DEFAULT.write(default & !MTRR_ENABLE);
        asm!("wbinvd", options(nostack, preserves_flags));
        for &(slot, base_val, mask_val) in &updates {
            MTRR_PHYS_BASE.at(2 * u32::from(slot)).write(base_val);
            MTRR_PHYS_BASE.at(2 * u32::from(slot) + 1).write(mask_val);
        }
        asm!("wbinvd", options(nostack, preserves_flags));
        MTRR_DEFAULT.write(default);
    }
    crate::output::arguments(format_args!(
        "HOST Reims MTRR carved WB pa={start:#x} bytes={bytes:#x} default={default:#x} updates={}\n",
        updates.len()
    ));
    Ok(())
}

/// Say why a write-back check refused a range: the root, the paging mode and
/// the entry each level of the walk for the range's first page read, up to the
/// level that is not present. Called only after a refusal, so the log names the
/// level that is missing instead of leaving the range to be guessed at.
pub(crate) fn explain(cpu: u64, physical: u64, bytes: usize, table_offset: u64) {
    use crate::cpu::msr::PAT;
    use core::arch::asm;
    let (cr3, cr4): (u64, u64);
    // SAFETY: read-only architectural control registers at CPL0, in the same
    // context that just walked these tables.
    unsafe {
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    let levels = if cr4 & (1 << 12) != 0 { 5 } else { 4 };
    // SAFETY: CPUID PAT was already required by the check that refused.
    let pat = unsafe { PAT.read() };
    crate::output::arguments(format_args!(
        "HOST MEMORY walk cpu={cpu:#x} physical={physical:#x} bytes={bytes:#x} root={:#x} \
         levels={levels} pat={pat:#x}\n",
        cr3 & ADDRESS
    ));
    let mut table = cr3 & ADDRESS;
    for level in (0..levels).rev() {
        let index = ((cpu >> (12 + 9 * level)) & 511) as usize;
        let at = table_offset
            .wrapping_add(table)
            .wrapping_add(index as u64 * 8);
        // SAFETY: the physmap's table frames, read exactly as the refusal did.
        let entry = unsafe { (at as *const u64).read_volatile() };
        crate::output::arguments(format_args!(
            "HOST MEMORY walk level={level} index={index} entry={entry:#x}\n"
        ));
        if entry & 1 == 0 || level == 0 || entry & (1 << 7) != 0 {
            return;
        }
        table = entry & ADDRESS;
    }
}

/// AMD's effective DRAM routing is additional to the common PAT/MTRR fields.
/// Reuse the one native capture/query owner, including fixed-attribute visibility
/// restoration. A captured image alone is never a live cache-policy grant.
fn verify_amd_writeback(
    cpu: u64,
    physical: u64,
    bytes: usize,
    table_offset: u64,
    bar2: crate::handoff::Region,
) -> Result<(), MemoryError> {
    use crate::native_smp::{firmware, memory_types::Image};
    fn unavailable<E>(_: E) -> MemoryError {
        MemoryError::CacheAttributeUnavailable
    }
    // SAFETY: initialize's contract excludes migration, root/cache writers
    // and IRQ allocation. This is the current CPL0 processor; observe
    // restores AMD's read-visibility control without changing routing.
    let before = unsafe { firmware::observe_boxed() }.map_err(unavailable)?;
    let image = Image::from_snapshot(&before).map_err(unavailable)?;
    // TOM2 and RAM MTRRs do not describe the PCI BAR. Still verify the
    // translation, PAT selection and stable processor state on every core.
    if !bar2.matches_reims_bar2(physical, bytes as u64) {
        image
            .writeback_ram(physical, bytes as u64)
            .map_err(unavailable)?;
    }
    if !before.pat_valid || before.apic_id().is_none() {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    verify_mappings(
        cpu,
        physical,
        bytes,
        before.cr3 & ADDRESS,
        if before.cr4 & (1 << 12) != 0 { 5 } else { 4 },
        before.pat,
        |table, index| {
            let address = table_offset
                .checked_add(table)?
                .checked_add(index as u64 * 8)?;
            // SAFETY: initialize pins each root-reachable table page;
            // the index stays inside its readable 4 KiB mapping.
            Some(unsafe { (address as *const u64).read_volatile() })
        },
    )?;
    // SAFETY: the same actor-local exclusion remains held through validation.
    let after = unsafe { firmware::observe_boxed() }.map_err(unavailable)?;
    if before.apic_id() != after.apic_id()
        || before.cr0 != after.cr0
        || before.cr3 != after.cr3
        || before.cr4 != after.cr4
        || before.efer != after.efer
    {
        return Err(MemoryError::CacheAttributeUnavailable);
    }
    before.same_memory_types(&after).map_err(unavailable)
}
