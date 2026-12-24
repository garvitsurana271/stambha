use super::*;
use crate::options::SHADOW_WINDOWS;
use stela_engine::machine::Regime;
use stela_engine::machine::mmu::{Controls, Regime as Translated, Requester, SPRR_CONFIG_EN, Sprr};

/// Guest RAM, and the table pages' guest addresses at its start.
const RAM: u64 = 0x8_0000_0000;
const ROOT: u64 = RAM;
const MIDDLE: u64 = RAM + 0x4000;
const LEAVES: u64 = RAM + 0x10_0000;
/// The region the leaf tables map: each table 32 MiB of it, which is what
/// one block maps too.
const UPPER: u64 = 0xffff_fe00_0000_0000;
const LOWER: u64 = 0x1_0000_0000;
const DEVICE: u64 = 0x2_0000_0000;
/// A page descriptor's valid and table bits and Access flag.
const LEAF: u64 = 0b11 | 1 << 10 | 0b11 << 8;
/// The bytes a level 2 block maps, and [`LEAF`] as its descriptor.
const BLOCK: u64 = 1 << 25;
const BLOCK_LEAF: u64 = LEAF & !0b10;
const NOT_GLOBAL: u64 = 1 << 11;
const OUTPUT: u64 = 0x0000_ffff_ffff_c000;

struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 8) % bound
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// A guest's tables in RAM the host holds in `ranges`, read as the host's
/// descriptor reader does: the last range serves again.
struct Guest {
    words: Vec<u64>,
    ranges: Vec<RamRange>,
}

struct Reader<'a> {
    guest: &'a Guest,
    last: Option<RamRange>,
}

impl TableMemory for Reader<'_> {
    fn read_descriptor(&mut self, physical: u64) -> Option<u64> {
        let last = self
            .last
            .filter(|range| physical.wrapping_sub(range.guest) < range.bytes);
        if last.is_none() {
            let ranges = &self.guest.ranges;
            let index = ranges.partition_point(|range| range.guest <= physical);
            let range = ranges[index.checked_sub(1)?];
            if physical - range.guest >= range.bytes {
                return None;
            }
            self.last = Some(range);
        }
        self.guest
            .words
            .get(((physical - RAM) / 8) as usize)
            .copied()
    }
    fn update_descriptor(&mut self, _: u64, _: u64, _: u64) -> Option<bool> {
        unreachable!("the walker updates no descriptor")
    }
}

impl Guest {
    /// `tables` leaf tables under both halves' roots, and RAM in fourteen
    /// ranges with holes, as the board's.
    fn new(tables: u64) -> Self {
        let mut ranges = Vec::new();
        let mut start = RAM;
        for n in 0..14u64 {
            let bytes = (64 << 20) + (n * 0x3000);
            ranges.push(RamRange {
                guest: start,
                host: 0x1_0000_0000 + n * 0x1000_0000,
                bytes,
            });
            // Every third range leaves a hole behind it.
            start += bytes + if n % 3 == 2 { 0x8000 } else { 0 };
        }
        let mut words = alloc::vec![0; ((LEAVES - RAM + tables * 0x4000) / 8) as usize];
        // 47-bit halves of 16 KiB granules: levels 1, 2 and 3. The two
        // regions differ in the level 1 index and share the tables below.
        for region in [LOWER, UPPER] {
            words[((ROOT - RAM) / 8 + (region >> 36 & 0x7ff)) as usize] = MIDDLE | 0b11;
        }
        for table in 0..tables {
            words[((MIDDLE - RAM) / 8 + (LOWER >> 25 & 0x7ff) + table) as usize] =
                (LEAVES + table * 0x4000) | 0b11;
            words[((MIDDLE - RAM) / 8 + (UPPER >> 25 & 0x7ff) + table) as usize] =
                (LEAVES + table * 0x4000) | 0b11;
        }
        Self { words, ranges }
    }

    fn reader(&self) -> Reader<'_> {
        Reader {
            guest: self,
            last: None,
        }
    }

    fn leaf(&mut self, page: u64) -> &mut u64 {
        &mut self.words[((LEAVES - RAM) / 8 + page) as usize]
    }

    /// Map the 32 MiB after the `tables` leaf tables' as one block, in both
    /// regions.
    fn set_block(&mut self, tables: u64, descriptor: u64) {
        for region in [LOWER, UPPER] {
            let index = (MIDDLE - RAM) / 8 + (region >> 25 & 0x7ff) + tables;
            self.words[index as usize] = descriptor;
        }
    }
}

fn regime() -> Regime {
    Regime {
        controls: Controls {
            sctlr: 1 | 1 << 2 | 1 << 12,
            // Both halves of 47 bits and 16 KiB granules, 48-bit outputs.
            tcr: 17 | 17 << 16 | 2 << 14 | 1 << 30 | 5 << 32,
            ttbr0: ROOT,
            ttbr1: ROOT,
            // Normal Write-Back, Device-nGnRE, Tagged, Non-cacheable.
            mair: 0x44_f0_04_ff,
            tagged: true,
            sprr: Sprr {
                config: SPRR_CONFIG_EN,
                el1: 0x3322_3311_3322_3311,
                el0: 0x0000_3300_2222_0033,
                ..Sprr::default()
            },
            regime: Translated::El20,
            ..Controls::default()
        },
        requester: Requester {
            el: 2,
            pan: false,
            unprivileged: false,
            guarded: false,
        },
        watch: Default::default(),
        tag_checks: [false; 2],
    }
}

/// Fault-around as the host did it, one walk and one RAM lookup per page
/// for each leaf: what [`Around::map`] must equal.
#[allow(clippy::too_many_arguments)]
fn walked(
    regime: &Regime,
    guest: &Guest,
    devices: &Tlb,
    guarded: bool,
    lower: bool,
    walk_table: Option<WalkTable>,
    entries: *mut u64,
    extents: &mut Extents,
    window: u64,
    address: u64,
) -> Option<u64> {
    if devices
        .device_physical(address, regime.requester, false)
        .is_some()
    {
        return None;
    }
    let host_physical = |guest_page| ram::run(&guest.ranges, guest_page).map(|(host, _)| host);
    let memory: &mut dyn TableMemory = &mut guest.reader();
    let outcome = match &walk_table {
        Some(table) => mmu::translate_from(
            &regime.controls,
            table,
            address,
            Access::Read,
            regime.requester,
            memory,
        ),
        None => mmu::translate(
            &regime.controls,
            address,
            Access::Read,
            regime.requester,
            memory,
        ),
    };
    let Outcome::Mapped(translation) = outcome else {
        return None;
    };
    if regime.watch.blocks(address & !(PAGE - 1))
        || regime.tag_blocks(address, translation.attributes)
    {
        return None;
    }
    host_physical(translation.physical & !(PAGE - 1))?;
    if (lower && translation.global)
        || (regime.tag_checks[usize::from(!lower)] && translation.attributes == attributes::TAGGED)
    {
        return None;
    }
    let rights = rights(&translation, guarded);
    let (first, last) = shadow::window(address, translation.size, window);
    if (first ^ address) >> 21 != 0 || (last ^ address) >> 21 != 0 {
        return None;
    }
    let physical = translation
        .physical
        .wrapping_sub(address)
        .wrapping_add(first);
    let mut page = first;
    let mut mapped = 0;
    loop {
        // SAFETY: the caller's table of 512 entries.
        let entry = unsafe { entries.add((page >> 12 & 511) as usize) };
        // SAFETY: as above.
        let absent = unsafe { entry.read_volatile() } & shadow_leaf::PRESENT == 0;
        if absent
            && !regime.watch.blocks(page)
            && let Some(host) = host_physical(physical.wrapping_add(page - first))
        {
            // SAFETY: as above.
            unsafe { entry.write_volatile((host & ADDRESS) | rights) };
            mapped += 1;
        }
        if page >= last & !(PAGE - 1) {
            break;
        }
        page += PAGE;
    }
    if mapped != 0 {
        extents.record(address, translation.size, translation.global);
    }
    Some(mapped)
}

/// Every leaf around a fault gets the entries, the count and the extents a
/// walk of its own gave it, whatever its descriptor holds: runs that share
/// the fault's leaf but for the address, other permissions, types and
/// Access flags, devices, holes in RAM and pages across two ranges, with
/// watchpoints, Tag Checks, cached device translations, entries present
/// already, CTRR, PAN and either half, in every window `--shadow-window`
/// takes. A block is wider than any of them, so there the window alone
/// bounds what a granule filled again maps.
#[test]
fn every_leaf_around_a_fault_is_mapped_as_its_own_walk_maps_it() {
    const TABLES: u64 = 2;
    let mut random = Random(0x0a5e_11ed_5eed);
    let mut guest = Guest::new(TABLES);
    let end = guest.ranges.last().map(|r| r.guest + r.bytes).unwrap() - RAM;
    let (mut none, mut some, mut beside) = (0u64, 0u64, 0u64);
    // The pages mapped from page leaves and from blocks, by window.
    let mut pages = [[0u64; SHADOW_WINDOWS.len()]; 2];
    for round in 0..4000 {
        // Runs of leaves alike but for their address, broken here and there.
        let mut page = 0;
        while page < 256 {
            let kind = LEAF
                | random.below(4) << 2
                | random.below(4) << 6
                | random.below(4) << 53
                | if random.chance(50) { NOT_GLOBAL } else { 0 };
            let mut output = RAM + random.below(end);
            if random.chance(30) {
                // Across a boundary of the ranges or a hole.
                let range = guest.ranges[random.below(14) as usize];
                output = range.guest + range.bytes - random.below(4) * 0x4000;
            }
            for _ in 0..1 + random.below(24) {
                let mut leaf = kind | output & OUTPUT;
                output += 0x4000;
                match random.below(20) {
                    0 => leaf = 0,
                    1 => leaf &= !(1 << 10),
                    2 => leaf ^= 1 << random.below(64),
                    3 => leaf = kind | DEVICE,
                    _ => {}
                }
                *guest.leaf(page) = leaf;
                page += 1;
            }
        }
        let block = BLOCK_LEAF
            | random.below(4) << 2
            | random.below(4) << 6
            | random.below(4) << 53
            | if random.chance(50) { NOT_GLOBAL } else { 0 };
        guest.set_block(TABLES, block | (RAM + random.below(end)) & !(BLOCK - 1));
        let size = random.below(SHADOW_WINDOWS.len() as u64) as usize;
        let window = SHADOW_WINDOWS[size] << 10;
        let lower = random.chance(40);
        let in_block = random.chance(25);
        let region = if lower { LOWER } else { UPPER } + if in_block { TABLES * BLOCK } else { 0 };
        let mut regime = regime();
        regime.requester.pan = random.chance(30);
        if lower && random.chance(60) {
            regime.requester.el = 0;
        }
        if random.chance(40) {
            regime.controls.sprr = Sprr::default();
        }
        if random.chance(20) {
            regime.tag_checks = [random.chance(50), random.chance(50)];
        }
        if random.chance(30) {
            let first = region + random.below(4 << 20);
            regime.watch.ranges[0] = (first, first + random.below(0x3000));
            if random.chance(50) {
                regime.watch.pass[0] = Some(first & !(PAGE - 1));
            }
        }
        if random.chance(30) {
            let first = (RAM + random.below(end)) & !(PAGE - 1);
            regime.controls.ctrr.memory[0] = Some((first, first + 0x20_0fff));
        }
        let guarded = random.chance(50);
        let mut devices = Tlb::default();
        for _ in 0..40 {
            let address = region + random.below(256 * 4) * PAGE;
            let write = random.chance(20);
            let fault = address | random.below(PAGE);
            let access = if write { Access::Write } else { Access::Read };
            let (outcome, table, leaf) = mmu::translate_leaf(
                &regime.controls,
                fault,
                access,
                regime.requester,
                &mut guest.reader(),
            );
            let Outcome::Mapped(translation) = outcome else {
                continue;
            };
            if ram::run(&guest.ranges, translation.physical).is_none() {
                devices.record_device(fault, regime.requester, translation);
                continue;
            }
            let mut before = alloc::vec![0u64; 512];
            for entry in &mut before {
                if random.chance(10) {
                    *entry = 0xabc0_0021;
                }
            }
            let mut after = before.clone();
            let around = Around {
                regime: &regime,
                ram: &guest.ranges,
                devices: &devices,
                guarded,
                lower,
                window,
                walked: Walked { table, leaf },
            };
            let mut old_extents = Extents::new();
            let mut new_extents = Extents::new();
            let mut memory = guest.reader();
            let restored =
                (0..4).map(|_| crate::shadow_fills::granule(fault, random.below(128) as u32));
            let targets: Vec<u64> = shadow::around(fault, translation.size, window)
                .chain(restored)
                .collect();
            for target in targets {
                let old = walked(
                    &regime,
                    &guest,
                    &devices,
                    guarded,
                    lower,
                    table,
                    before.as_mut_ptr(),
                    &mut old_extents,
                    window,
                    target,
                );
                // SAFETY: 512 entries of this test's.
                let new = unsafe {
                    around.map(&mut memory, after.as_mut_ptr(), &mut new_extents, target)
                };
                assert_eq!(old, new, "round {round} {target:#x} {regime:#x?}");
                assert_eq!(before, after, "round {round} {target:#x} {regime:#x?}");
                assert_eq!(old_extents, new_extents);
                match new {
                    Some(mapped) => {
                        some += 1;
                        pages[usize::from(in_block)][size] += mapped;
                    }
                    None => none += 1,
                }
                beside += u64::from(leaf.is_some_and(|leaf| {
                    mmu::translate_beside(
                        &regime.controls,
                        &leaf,
                        target,
                        Access::Read,
                        &mut guest.reader(),
                    )
                    .is_some()
                }));
            }
        }
    }
    assert!(
        none > 10_000 && some > 10_000 && beside > 10_000,
        "{none} {some} {beside}"
    );
    assert!(
        pages.as_flattened().iter().all(|&pages| pages > 10_000),
        "{pages:?}"
    );
}

/// Nanoseconds the three leaves around a fault take, each by a walk of its
/// own as before and as [`Around::map`] does them: with the caches warm,
/// and with 1 MiB of other memory read between two faults, as guest code
/// between faults evicts them. Nine leaves in ten share their run's bits.
#[test]
#[ignore = "a timing, run alone"]
fn fault_around_cost() {
    const TABLES: u64 = 64;
    const FAULTS: usize = 20_000;
    let mut random = Random(0x7e57_1234_5678);
    let mut guest = Guest::new(TABLES);
    for page in 0..TABLES * 2048 {
        let other = if random.chance(10) { 1 << 7 } else { 0 };
        *guest.leaf(page) = LEAF | other | (RAM + (page * 0x4000) % (800 << 20)) & OUTPUT;
    }
    let regime = regime();
    let devices = Tlb::default();
    // One shadow table for each 2 MiB the leaf tables map.
    let mut shadow = alloc::vec![0u64; (TABLES * 16 * 512) as usize];
    let noise: Vec<u64> = (0..1 << 17).collect();
    let faults: Vec<u64> = (0..FAULTS)
        .map(|_| UPPER + random.below(TABLES << 25))
        .collect();
    let mut sum = 0u64;
    let mut run = |new: bool, cold: bool, window: u64| {
        shadow.fill(0);
        let mut extents = Extents::without_global();
        let (mut nanoseconds, mut pages) = (0, 0);
        for &fault in &faults {
            let (outcome, table, leaf) = mmu::translate_leaf(
                &regime.controls,
                fault,
                Access::Read,
                regime.requester,
                &mut guest.reader(),
            );
            let Outcome::Mapped(translation) = outcome else {
                panic!("{fault:#x} {outcome:?}");
            };
            let at = ((fault - UPPER) >> 21) as usize * 512;
            let entries = shadow[at..at + 512].as_mut_ptr();
            if cold {
                sum = sum.wrapping_add(noise.iter().step_by(8).sum::<u64>());
            }
            let started = std::time::Instant::now();
            let targets = shadow::around(fault, translation.size, window);
            if new {
                let around = Around {
                    regime: &regime,
                    ram: &guest.ranges,
                    devices: &devices,
                    guarded: true,
                    lower: false,
                    window,
                    walked: Walked { table, leaf },
                };
                let mut memory = guest.reader();
                for target in targets {
                    // SAFETY: the 512 entries taken above.
                    pages += unsafe { around.map(&mut memory, entries, &mut extents, target) }
                        .unwrap_or(0);
                }
            } else {
                for target in targets {
                    pages += walked(
                        &regime,
                        &guest,
                        &devices,
                        true,
                        false,
                        table,
                        entries,
                        &mut extents,
                        window,
                        target,
                    )
                    .unwrap_or(0);
                }
            }
            nanoseconds += started.elapsed().as_nanos();
        }
        (nanoseconds as f64 / FAULTS as f64, pages)
    };
    let [narrow, wider @ ..] = SHADOW_WINDOWS.map(|window| window << 10);
    for _ in 0..7 {
        let [warm_old, warm_new] = [false, true].map(|new| run(new, false, narrow));
        let [cold_old, cold_new] = [false, true].map(|new| run(new, true, narrow));
        assert_eq!((warm_old.1, cold_old.1), (warm_new.1, cold_new.1));
        std::println!(
            "ns_per_fault warm walked={:.1} beside={:.1} cold walked={:.1} beside={:.1}",
            warm_old.0,
            warm_new.0,
            cold_old.0,
            cold_new.0
        );
        // `--shadow-window`'s wider ones: what the leaves they add cost.
        for window in wider {
            let [warm, cold] = [false, true].map(|cold| run(true, cold, window));
            std::println!(
                "ns_per_fault window={}K warm beside={:.1} cold beside={:.1} pages={:.1}",
                window >> 10,
                warm.0,
                cold.0,
                warm.1 as f64 / FAULTS as f64
            );
        }
    }
    std::hint::black_box(sum);
}
