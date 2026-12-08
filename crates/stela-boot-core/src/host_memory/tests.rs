use super::*;
use alloc::{format, string::ToString};

/// The split before the code budget ([`code_budget`]) moves bytes between
/// the heap and the window: the guest, the pool, the heap's floor and
/// target and the shortfall are decided here, and the tests of those use
/// it. A shortfall is [`sizes`]' own.
fn staged(free: u64, cores: usize, runners: usize) -> Result<Sizes> {
    let estimate = estimate(free, cores, runners)?;
    if estimate.guest >= GUEST_FLOOR {
        return Ok(estimate);
    }
    sizes(free, cores, runners, GpuMemory::Own)
}

/// Free RAM a PC of `installed` GiB shows Stela: firmware keeps about 3 %.
fn free(installed: u64) -> u64 {
    installed * GIB / 32 * 31
}

#[test]
fn every_host_size_keeps_the_parts_in_bounds_and_the_guest_above_its_floor() {
    for (installed, runners) in [
        (8, 2),
        (8, 4),
        (8, 8),
        (16, 8),
        (32, 8),
        (128, 8),
        (128, 64),
        (2048, 8),
        (2048, 64),
    ] {
        let free = free(installed);
        let sizes = staged(free, runners, runners).unwrap();
        let floor = HEAP_FLOOR + sizes.code.window - FLOOR_WINDOW;
        assert!((floor..=HEAP_CEILING.max(floor)).contains(&sizes.heap));
        assert!(sizes.guest >= GUEST_FLOOR);
        assert_eq!(
            sizes.heap + sizes.code.bytes + sizes.pool + sizes.guest,
            free
        );
        // The pool maps each sharer's guest DRAM once, or its base and a
        // halves' sizes if less, up to its cap.
        let sharers = (runners as u64).min(POOL_SHARERS);
        let (lower, upper) = pool_halves(sizes.guest);
        let each = (sizes.guest / POOL_SHARE).min(lower + upper);
        let wanted = sharers * each;
        let cap = sharers * POOL_PER_RUNNER;
        let floor = POOL_FLOOR.max(runners as u64 * POOL_RUNNER_FLOOR);
        assert!(
            sizes.pool == cap || sizes.pool + ALIGNMENT * 2 >= wanted,
            "{installed} GiB"
        );
        assert!(sizes.pool <= wanted.max(floor) || sizes.pool == cap);
    }
}

#[test]
fn an_8_gib_host_gives_the_guest_what_the_parts_leave() {
    let sizes = staged(free(8), 8, 8).unwrap();
    // The floor less the 16 MiB the 496 MiB window lacks of 512 MiB.
    assert_eq!(sizes.code.window, 496 * MIB);
    assert_eq!(sizes.heap, HEAP_FLOOR - 16 * MIB);
    assert_eq!(sizes.code.bytes, 512 * MIB);
    // 8 runners' sixty-fourths of the guest's 4 GiB, not of all 7.75 GiB.
    assert_eq!(sizes.pool, 512 * MIB);
    assert_eq!(sizes.guest, 4112 * MIB);
}

#[test]
fn a_16_gib_host_takes_a_sixteenth_for_its_window_and_the_heap_target() {
    let sizes = staged(free(16), 8, 8).unwrap();
    // A sixteenth of its 15.5 GiB free (992 MiB, past 8 runners' 96 MiB
    // each), and each executor's 2 MiB of its own.
    assert_eq!(sizes.code.window, 992 * MIB);
    assert_eq!(sizes.code.bytes, 1008 * MIB);
    // The target plus a byte per window byte past 512 MiB: an eighth, the
    // window and 16 MiB per PE are under it, and the guest keeps its room.
    assert_eq!(sizes.heap, HEAP_TARGET + 480 * MIB);
    assert!(sizes.guest > 9 * GIB);
}

/// The guest's working set of code does not shrink with its PEs, so a host
/// whose guest keeps its room takes a sixteenth of its free RAM for the
/// window whatever its PEs, with the heap on its target for that window:
/// 2 PEs took 192 MiB and 4 took 384 MiB on any host.
#[test]
fn the_window_follows_the_hosts_memory_not_its_pes() {
    for (installed, window) in [(16, 992), (32, 1984), (48, 2048), (128, 2048)] {
        for runners in [1, 2, 4, 6, 8, 12] {
            let free = free(installed);
            let sizes = staged(free, runners, runners).unwrap();
            assert_eq!(
                sizes.code.window,
                window * MIB,
                "{installed} GiB, {runners} PEs"
            );
            let shared = shared_heap(free, runners, sizes.code.window);
            assert_eq!(
                sizes.heap,
                shared.max(heap_target(shared, sizes.code.window))
            );
            assert!(sizes.guest >= GUEST_ROOM, "{installed} GiB, {runners} PEs");
        }
    }
    // An 8 GiB host's guest is under its room: each runner's share, or the
    // host's where that is less, as before.
    for (runners, window) in [(2, 192), (4, 384), (8, 496)] {
        let sizes = staged(free(8), runners, runners).unwrap();
        assert_eq!(sizes.code.window, window * MIB, "{runners} PEs");
    }
}

/// On hosts between, a window past its runners' share is the largest that
/// leaves the guest its room with the heap on its target; more RAM never
/// gives a smaller window.
#[test]
fn a_window_past_its_runners_share_leaves_the_guest_its_room() {
    let roomy = |free: u64, runners: usize, sizes: &Sizes| {
        let shared = shared_heap(free, runners, sizes.code.window);
        sizes.guest >= GUEST_ROOM
            && sizes.heap == shared.max(heap_target(shared, sizes.code.window))
    };
    for runners in [1, 2, 4, 8, 16, 24] {
        let (mut last, mut grown) = (0, 0);
        for free in (6 * GIB..72 * GIB).step_by(61 * MIB as usize) {
            let Ok(sizes) = staged(free, runners, runners) else {
                continue;
            };
            let window = sizes.code.window;
            assert!(window.is_multiple_of(CODE_ALIGNMENT));
            assert!(window <= window_share(free), "{runners} PEs, {free}");
            assert!(window >= last, "{runners} PEs, {free}");
            last = window;
            let each = runners as u64 * WINDOW_PER_RUNNER;
            let per_runner = estimate_within(free, runners, runners, each).unwrap();
            if window <= per_runner.code.window {
                continue;
            }
            grown += 1;
            assert!(roomy(free, runners, &sizes), "{runners} PEs, {free}");
            if window < window_share(free) {
                let more = estimate_within(free, runners, runners, window + CODE_ALIGNMENT);
                assert!(
                    !roomy(free, runners, &more.unwrap()),
                    "{runners} PEs, {free}"
                );
            }
        }
        // Up to 16 PEs the share passes each runner's on these hosts.
        assert_eq!(grown != 0, runners <= 16, "{runners} PEs");
    }
}

/// A 12 GiB host with 8 cores (11514 MiB free) takes a 704 MiB window,
/// 192 MiB more than 64 MiB per runner gave, and heap toward its target
/// until the guest has only its room.
#[test]
fn a_12_gib_8_core_host_takes_a_larger_window_and_heap_from_its_guest() {
    let sizes = staged(11514 * MIB, 8, 8).unwrap();
    assert_eq!(
        [sizes.heap, sizes.code.bytes, sizes.pool, sizes.guest].map(|b| b / MIB),
        [3940, 720, 710, 6144]
    );
    assert_eq!(sizes.guest, GUEST_ROOM);
}

/// A host whose guest the larger window would put under its floor keeps
/// 64 MiB per runner, and boots where it booted before.
#[test]
fn a_host_short_of_the_larger_window_falls_back_to_the_smaller() {
    // Two runners near the floor: 192 MiB of window would leave the guest
    // under 3 GiB, 128 MiB does not.
    let short = (5 * GIB / MIB..8 * GIB / MIB)
        .step_by(16)
        .map(|free| free * MIB)
        .find(|&free| {
            let large = estimate_within(free, 2, 2, 2 * WINDOW_PER_RUNNER).unwrap();
            let small = estimate_within(free, 2, 2, 2 * SMALL_WINDOW_PER_RUNNER).unwrap();
            large.guest < GUEST_FLOOR && small.guest >= GUEST_FLOOR
        })
        .expect("a host the fallback lets boot");
    let sizes = staged(short, 2, 2).unwrap();
    assert_eq!(sizes.code.window, 2 * SMALL_WINDOW_PER_RUNNER);
    assert!(sizes.guest >= GUEST_FLOOR);
    // With a little more RAM the larger window fits.
    let roomy = sizes_of(short + 512 * MIB);
    assert_eq!(roomy.code.window, 2 * WINDOW_PER_RUNNER);
}

fn sizes_of(free: u64) -> Sizes {
    staged(free, 2, 2).unwrap()
}

#[test]
fn a_64_gib_host_grows_the_heap_with_its_share_window_and_pes() {
    let sizes = staged(free(64), 8, 8).unwrap();
    let heap = free(64) / HEAP_SHARE + HEAP_PER_WINDOW * 2048 * MIB + 8 * PE_HEAP;
    assert_eq!(sizes.heap, heap / ALIGNMENT * ALIGNMENT);
    assert!(HEAP_FLOOR < sizes.heap && sizes.heap < HEAP_CEILING);
    // The window's 2 GiB bound, under a sixteenth's 3.9 GiB.
    assert_eq!(sizes.code.bytes, 2064 * MIB);
    // Each runner's halves for the guest's 49 GiB, not a 64th.
    assert_eq!(sizes.pool, 1226 * MIB);
    assert!(sizes.pool < 8 * POOL_PER_RUNNER);
    assert!(sizes.guest > 48 * GIB);
}

/// Heap, code, pool and guest MiB for `runners` PEs at `free` GiB, or None
/// when the guest's floor does not fit.
#[test]
fn stelas_share_stops_growing_per_pe_past_what_each_pe_takes() {
    for (runners, free, expected) in [
        (2, 4, None),
        (2, 8, Some([2496, 196, 166, 5334])),
        (2, 16, Some([4608, 1028, 190, 10558])),
        (2, 30, Some([5792, 1924, 226, 22778])),
        (2, 128, Some([16384, 2052, 488, 112148])),
        (8, 4, None),
        (8, 8, Some([2816, 528, 538, 4310])),
        (8, 16, Some([4608, 1040, 756, 9980])),
        (8, 30, Some([5888, 1936, 896, 22000])),
        (8, 128, Some([16384, 2064, 1936, 110688])),
        (24, 4, None),
        (24, 8, Some([2816, 560, 768, 4048])),
        (24, 16, Some([4608, 1072, 768, 9936])),
        (24, 30, Some([6144, 1968, 894, 21714])),
        (24, 128, Some([16384, 2096, 1936, 110656])),
        (64, 4, None),
        (64, 8, None),
        (64, 16, Some([4608, 1152, 2048, 8576])),
        (64, 30, Some([6784, 2048, 2048, 19840])),
        (64, 128, Some([16384, 2176, 2048, 110464])),
    ] {
        let actual = staged(free * GIB, runners, runners)
            .ok()
            .map(|sizes| [sizes.heap, sizes.code.bytes, sizes.pool, sizes.guest].map(|b| b / MIB));
        assert_eq!(actual, expected, "{runners} PEs, {free} GiB");
        if let Some([_, _, pool, guest]) = actual {
            // The pool's total stays within an eighth of the guest, or each
            // runner's floor, whatever the PE count.
            assert!(
                pool <= (guest / 8).max(runners as u64 * 32),
                "{runners} {free}"
            );
        }
    }
}

/// The splits of measured boots' free RAM on 8 PEs, and the guest MiB each
/// boot gave:
/// - the 8 GiB VM, `HOST MEMORY free=7354M heap=2816M code=464M pool=452M
///   guest=3622M`: 58 MiB more guest;
/// - an 8 GB PC (7544 MiB free): 44 MiB more;
/// - the 12 GiB VM, `free=11514M heap=3008M code=720M pool=864M
///   guest=6922M`: 778 MiB less, to the heap's target;
/// - the 16 GiB VM, `free=15710M heap=3280M code=992M pool=1032M
///   guest=10406M`: 998 MiB less, to the heap's target at the window that
///   boot had;
/// - the 32 GB PC, `free=30242M heap=3672M code=1040M pool=2836M
///   guest=22694M`: 1044 MiB less, to a 1888 MiB window and its records.
#[test]
fn measured_boots_split_as_expected() {
    for (free, expected) in [
        (7354, [2752, 464, 458, 3680]),
        (HOST_8_GB / MIB, [2768, 480, 476, 3820]),
        (11514, [3940, 720, 710, 6144]),
        (15710, [4560, 992, 750, 9408]),
        (30242, [5796, 1904, 892, 21650]),
    ] {
        let sizes = staged(free * MIB, 8, 8).unwrap();
        assert_eq!(
            [sizes.heap, sizes.code.bytes, sizes.pool, sizes.guest].map(|b| b / MIB),
            expected,
            "{free} MiB free"
        );
    }
}

/// Installed GiB and cores to the split, and the guest MiB the sizing of
/// v0.1.0 gave (8 GiB: +372 at 2 cores, +226 at 4, +16 at 8; 64 GiB: +302;
/// 128 GiB: +628). 16 and 32 GiB hosts give the heap its target and the
/// window the host's share from the guest instead (16 GiB: -1882 at 4
/// cores, -746 at 8; 32 GiB: -1162).
#[test]
fn host_sizes_split_as_expected() {
    for (installed, cores, expected, before) in [
        (8, 2, [2496, 196, 158, 5086], 4714),
        (8, 4, [2688, 392, 284, 4572], 4346),
        (8, 8, [2800, 512, 512, 4112], 4096),
        (16, 4, [4576, 1000, 378, 9918], 11800 - 1882),
        (16, 8, [4576, 1008, 750, 9538], 10284 - 746),
        (32, 8, [6080, 2000, 906, 22758], 23920 - 1162),
        (64, 8, [10112, 2064, 1226, 50086], 49784),
        (128, 8, [16384, 2064, 1888, 106640], 106012),
    ] {
        let sizes = staged(free(installed), cores, cores).unwrap();
        let split = [sizes.heap, sizes.code.bytes, sizes.pool, sizes.guest].map(|b| b / MIB);
        assert_eq!(split, expected, "{installed} GiB, {cores} cores");
        assert!(split[3] >= before, "{installed} GiB, {cores} cores");
        // From 16 GiB up each runner's user half holds at least the 52 MiB
        // the 12 GiB VM filled, beside its kernel half.
        if installed >= 16 {
            let per = sizes.pool / cores as u64;
            assert!(per - upper_half(per, sizes.guest, 4096) >= 52 * MIB);
        }
    }
}

/// The 16 GiB PC that ran on the floor (`HOST MEMORY free=13590M heap=3072M
/// code=784M pool=744M guest=8990M`) and failed allocations with the heap
/// 2.6 GiB live gets the target at its share's window, more than a GiB
/// above the 2924 and 3168 MiB the 16 and 32 GiB PCs carved at most, and
/// the guest keeps its room.
#[test]
fn a_16_gib_pc_takes_the_heap_target_from_its_guest() {
    let sizes = staged(13590 * MIB, 8, 8).unwrap();
    assert_eq!(sizes.code.window, 848 * MIB);
    assert_eq!(sizes.heap, HEAP_TARGET + 336 * MIB);
    assert!(sizes.heap >= 3168 * MIB + GIB);
    assert!(sizes.guest >= GUEST_ROOM, "{sizes:?}");
}

/// What a 16 GiB PC's 8-hour session needed of its heap (issue 154's log,
/// 8 PEs, a 768 MiB window): 4063 MiB live at its peak, NAK's compile of
/// Core Animation's generic shader on top of 3.3 GiB, and room for the
/// largest allocation a boot has asked for (267 386 880 bytes, which a 3072
/// MiB heap with 192 MiB extents failed).
const LONG_SESSION_PEAK: u64 = 4063 * MIB;
const PEAK_WINDOW: u64 = 768 * MIB;
const LARGEST_ASKED: u64 = 267_386_880;

/// On 8 to 64 GiB hosts with 4 to 32 cores, a heap whose guest keeps more
/// than its room (the target or the host's share) holds that session's
/// peak and largest allocation, moved by the window's block records; a
/// guest at its room keeps it, so 12 GiB hosts stay short of it.
#[test]
fn hosts_past_the_guests_room_hold_a_long_sessions_heap_peak() {
    for installed in [8, 12, 16, 24, 32, 64] {
        for cores in [4, 8, 12, 16, 24, 32] {
            let free = free(installed);
            let sizes = staged(free, cores, cores).unwrap();
            assert_eq!(
                sizes.heap + sizes.code.bytes + sizes.pool + sizes.guest,
                free
            );
            assert!(sizes.guest >= GUEST_FLOOR, "{installed} GiB, {cores} cores");
            let need = (LONG_SESSION_PEAK + LARGEST_ASKED + HEAP_PER_WINDOW * sizes.code.window)
                .saturating_sub(HEAP_PER_WINDOW * PEAK_WINDOW);
            if sizes.guest > GUEST_ROOM {
                assert!(
                    sizes.heap >= need,
                    "{installed} GiB, {cores} cores: {sizes:?}"
                );
                // The target and the need move alike with the window: a
                // host on the target keeps 34 MiB past it.
                if sizes.heap == at_window(HEAP_TARGET, sizes.code.window) {
                    assert_eq!(sizes.heap - need, 34 * MIB);
                }
            } else {
                assert!(installed <= 12, "{installed} GiB, {cores} cores");
            }
        }
    }
    // The 16 GiB host on 8 PEs is on the target, moved from the session's
    // window to its share's.
    let sizes = staged(free(16), 8, 8).unwrap();
    let moved = HEAP_PER_WINDOW * (sizes.code.window - PEAK_WINDOW);
    assert_eq!(
        sizes.heap - (LONG_SESSION_PEAK + LARGEST_ASKED + moved),
        34 * MIB
    );
}

/// The target only takes from a guest above its room, never below it, and
/// never gives a host less heap than its share or floor.
#[test]
fn the_heap_target_leaves_the_guest_its_room() {
    for runners in [1, 2, 4, 8, 16, 24, 64] {
        for free in (6 * GIB..40 * GIB).step_by(61 * MIB as usize) {
            let Ok(sizes) = staged(free, runners, runners) else {
                continue;
            };
            let shared = shared_heap(free, runners, sizes.code.window);
            let target = at_window(HEAP_TARGET, sizes.code.window);
            assert!(sizes.heap >= shared, "{runners} PEs, {free}");
            assert!(sizes.heap <= shared.max(target), "{runners} PEs, {free}");
            assert!(sizes.heap.is_multiple_of(ALIGNMENT));
            if sizes.heap > shared {
                assert!(sizes.guest >= GUEST_ROOM, "{runners} PEs, {free}");
                // Short of the target only where one alignment more would
                // take the guest under its room.
                if sizes.heap < target {
                    let more = split(free, sizes.heap + ALIGNMENT, sizes.code, runners, runners);
                    assert!(more.guest < GUEST_ROOM, "{runners} PEs, {free}");
                }
            }
        }
    }
}

#[test]
fn an_8_gib_host_keeps_its_heap_floor() {
    for runners in [2, 4, 8] {
        let sizes = staged(free(8), runners, runners).unwrap();
        assert_eq!(sizes.heap, shared_heap(free(8), runners, sizes.code.window));
        assert!(sizes.guest < GUEST_ROOM);
    }
}

#[test]
fn a_2_tib_host_caps_every_part() {
    let sizes = staged(free(2048), 8, 8).unwrap();
    assert_eq!(sizes.heap, HEAP_CEILING);
    assert_eq!(sizes.code.bytes, 2064 * MIB);
    assert_eq!(sizes.pool, 8 * POOL_PER_RUNNER);
    assert_eq!(sizes.guest, free(2048) - 24 * GIB - 2064 * MIB);
}

#[test]
fn the_heap_grows_with_the_host_between_its_bounds() {
    let small = staged(free(32), 8, 8).unwrap().heap;
    let large = staged(free(64), 8, 8).unwrap().heap;
    assert!(HEAP_FLOOR < small && small < large && large < HEAP_CEILING);
}

#[test]
fn too_little_ram_says_how_much_is_needed() {
    let refusal = staged(4 * GIB, 8, 8).unwrap_err();
    assert_eq!(
        refusal.to_string(),
        "this PC has 4.0 GB of RAM free; Stambha needs at least 7 GB free: \
         3 GB for macOS and the rest for its own memory"
    );
    let two_cores = staged(5 * GIB, 2, 2).unwrap_err();
    assert!(
        two_cores.to_string().contains("at least 6 GB"),
        "{two_cores}"
    );
    assert!(staged(6 * GIB, 2, 2).is_ok());
    assert!(staged(free(8), 2, 2).is_ok());
}

#[test]
fn parked_executors_add_only_their_reserves() {
    let parked = staged(free(16), 12, 8).unwrap();
    let rest = free(16) - parked.heap - parked.code.bytes;
    let share = 8 * rest / (POOL_SHARE + 8);
    let grown = 8 * (2048 * (LOWER_BASE + UPPER_BASE) + 3 * rest) / (2048 + 3 * 8);
    let running = share.min(grown) / ALIGNMENT * ALIGNMENT;
    assert_eq!(parked.pool, running + 4 * 4 * MIB);
}

/// The free RAM an 8 GB host with eight cores shows the loader with no pack
/// read (`HOST MEMORY free=7544M`).
const HOST_8_GB: u64 = 7544 * MIB;

#[test]
fn an_8_gb_pc_keeps_a_sixteenth_for_the_pack() {
    let budget = pack_budget(HOST_8_GB, 8, 8, GpuMemory::Own);
    assert_eq!(budget, 470 * MIB);
    // An 845 MB pack, which stopped such a host's boots, no longer fits whole,
    // and what is read of it leaves the parts and the guest's floor.
    assert!(budget < 845_496_619);
    let sizes = staged(HOST_8_GB - budget - PACK_MARGIN, 8, 8).unwrap();
    assert!(sizes.guest > GUEST_FLOOR + 200 * MIB, "{sizes:?}");
    assert_eq!(pack_budget(free(8), 8, 8, GpuMemory::Own), 496 * MIB);
}

#[test]
fn a_16_gb_pc_keeps_about_a_gigabyte_for_the_pack() {
    assert_eq!(pack_budget(free(16), 8, 8, GpuMemory::Own), 992 * MIB);
}

/// The bytes a second of a USB 2 stick and of a USB 3 one read under the
/// firmware.
const USB_2: u64 = 35_000_000;
const USB_3: u64 = 100_000_000;
/// The pack of boot 23 (`Opening the translation cache (498 MB, ...)`).
const PACK_23: u64 = 498_000_000;

#[test]
fn a_16_gb_pc_reads_the_first_quarter_gigabyte_of_its_pack_ahead() {
    // The budget less a 498 MB pack's indexes (about 6 MiB).
    let room = pack_budget(free(16), 8, 8, GpuMemory::Own) - 6 * MIB;
    let bound = preload_bound(room);
    assert_eq!(bound, 246 * MIB);
    // Three quarters of the room still grows the window and the guest.
    assert!(room - bound >= 3 * room / 4 - ALIGNMENT);
    // An 8 GB PC reads ahead a fourth of its smaller room.
    assert_eq!(
        preload_bound(pack_budget(free(8), 8, 8, GpuMemory::Own) - 6 * MIB),
        122 * MIB
    );
    // A larger PC reads no more than the most.
    assert_eq!(
        preload_bound(pack_budget(free(128), 16, 16, GpuMemory::Own)),
        PRELOAD_MOST
    );
    // A room that holds little reads nothing ahead.
    assert_eq!(preload_bound(PRELOAD_FLOOR * PRELOAD_SHARE - 1), 0);
    assert_eq!(preload_bound(0), 0);
}

/// The pack of the 2026-11-23 boots on the 16 GB laptop: 533 MB in five
/// segments, 1.7 MB of indexes, the first 72 MiB read ahead by the loader.
const PACK_1123: u64 = 533_202_872;
const INDEXES_1123: u64 = 1_703_824;
const AHEAD_1123: u64 = 72 * MIB;

#[test]
fn a_16_gb_pc_holds_its_whole_pack_in_the_background_and_still_grows_its_window() {
    let host = free(16);
    let budget = pack_budget(host, 8, 8, GpuMemory::Own);
    let room = budget - INDEXES_1123 - AHEAD_1123;
    let left = PACK_1123 - AHEAD_1123;
    let bulk = bulk_bound(room, left);
    // All of it: the pack fits the room the budget leaves.
    assert_eq!(bulk, left);
    assert!(bulk < BULK_MOST);
    // The parts as the loader leaves them: without the preload all the room
    // goes to the window and the guest; with it what the pack leaves does.
    let held = INDEXES_1123 + AHEAD_1123;
    let without = sizes_with_room(host - held, 8, 8, room, GpuMemory::Own).unwrap();
    let with = sizes_with_room(host - held - bulk, 8, 8, room - bulk, GpuMemory::Own).unwrap();
    // The heap moves with the window alone (its block records).
    assert_eq!(with.pool, without.pool);
    assert_eq!(
        with.heap - with.code.window,
        without.heap - without.code.window
    );
    assert!(with.code.window <= without.code.window);
    assert!(with.code.window >= without.code.window - bulk / 2);
    assert!(with.guest >= without.guest - bulk);
    assert!(with.guest > 2 * GUEST_FLOOR);
    // An 8 GB PC holds as much as its room, the records used first.
    let small = pack_budget(free(8), 8, 8, GpuMemory::Own) - INDEXES_1123 - AHEAD_1123;
    assert_eq!(bulk_bound(small, left), small.min(left));
    let sizes = sizes_with_room(free(8) - held - small, 8, 8, 0, GpuMemory::Own).unwrap();
    assert!(sizes.guest >= GUEST_FLOOR);
    // No room, or one below the floor, holds nothing; a huge one the most.
    assert_eq!(bulk_bound(0, left), 0);
    assert_eq!(bulk_bound(PRELOAD_FLOOR - 1, left), 0);
    assert_eq!(bulk_bound(16 * GIB, 4 * GIB), BULK_MOST);
}

#[test]
fn a_preload_holds_the_boot_two_seconds_at_most_whatever_the_stick() {
    let bound = 246 * MIB;
    // Reading the whole pack before the guest would cost 14 s on USB 2 and
    // 5 s on USB 3: the reason the read stops at a time bound.
    assert_eq!(PACK_23 * 1000 / USB_2, 14_228);
    assert_eq!(PACK_23 * 1000 / USB_3, 4_980);
    // USB 2: the first 70 MB, in the two seconds.
    assert_eq!(preload_reads(bound, USB_2), (70_000_000, PRELOAD_MILLIS));
    // USB 3: 200 MB in two seconds, within the bound.
    assert_eq!(preload_reads(bound, USB_3), (200_000_000, PRELOAD_MILLIS));
    // A fast stick or an NVMe reads the bound and stops early.
    let (bytes, millis) = preload_reads(bound, 400_000_000);
    assert_eq!(bytes, bound);
    assert!(millis < 700, "{millis}");
    // A reader that reads nothing holds the boot no time.
    assert_eq!(preload_reads(0, USB_2), (0, 0));
}

#[test]
fn a_128_gb_pc_keeps_more_for_the_pack() {
    let budget = pack_budget(free(128), 16, 16, GpuMemory::Own);
    assert_eq!(budget, 7936 * MIB);
    let sizes = staged(free(128) - budget - PACK_MARGIN, 16, 16).unwrap();
    assert!(sizes.guest > 72 * GIB, "{sizes:?}");
}

#[test]
fn the_pack_gets_only_what_the_parts_and_the_guest_leave() {
    // Just above what eight cores need, the pack gets the rest, not its
    // share; below it, nothing, and the boot goes on without a pack.
    let needed = (6000..7200)
        .map(|mib| mib * MIB)
        .find(|&free| staged(free, 8, 8).is_ok())
        .unwrap();
    assert_eq!(pack_budget(needed, 8, 8, GpuMemory::Own), 0);
    // 100 MiB more leaves the pack about that much, less the margin: the
    // most that still fits.
    let budget = pack_budget(needed + 100 * MIB, 8, 8, GpuMemory::Own);
    assert!((PACK_FLOOR..=100 * MIB).contains(&budget), "{budget}");
    assert!(staged(needed + 100 * MIB - budget - PACK_MARGIN, 8, 8).is_ok());
    assert!(staged(needed + 100 * MIB - budget - ALIGNMENT - PACK_MARGIN, 8, 8).is_err());
    assert_eq!(pack_budget(4 * GIB, 8, 8, GpuMemory::Own), 0);
    for cores in [1, 2, 4, 8, 16, 64] {
        for free in (2 * GIB..40 * GIB).step_by(37 * MIB as usize) {
            let budget = pack_budget(free, cores, cores, GpuMemory::Own);
            assert!(budget.is_multiple_of(ALIGNMENT));
            assert!(budget <= free / PACK_SHARE);
            if budget != 0 {
                assert!(budget >= PACK_FLOOR);
                let left = free - budget - PACK_MARGIN;
                assert!(staged(left, cores, cores).is_ok(), "{free} {cores}");
            }
        }
    }
}

#[test]
fn the_guest_reports_the_dram_that_backs_it_not_the_hosts() {
    // The 8 GiB bench: 3920 MiB backed of 8190 MiB installed.
    let dram = guest_dram(0x1_ffe0_0000, 0xf500_0000);
    assert_eq!(dram.reported, 0xf500_0000);
    assert_eq!(dram.kept, 0x1_0ae0_0000);
    // `memSize` (the managed range above the carveouts and below the
    // framebuffer) stays within it, and tag storage sized from it lies at
    // the managed range's top.
    let dram_base = 0x100_0000_0000;
    let phys_base = dram_base + 32 * MIB;
    let managed = dram.reported - 32 * MIB - 16 * MIB;
    let value = stela_contracts::tag_storage::hand_off(phys_base, managed, dram.reported).unwrap();
    let base = stela_contracts::tag_storage::base(value);
    assert!(base >= phys_base);
    assert!(base + stela_contracts::tag_storage::bytes(dram.reported) <= phys_base + managed);
    // A host that backs everything it has keeps nothing.
    assert_eq!(guest_dram(8 * GIB, 8 * GIB).kept, 0);
}

/// Each runner's pool splits into the kernel half's 32 MiB and 1024th of
/// the guest and the user half's 48 MiB and 2048th; a pool smaller than
/// both (a sixty-fourth of a small guest, at 8 GiB) splits in their ratio.
#[test]
fn each_runners_pool_gives_the_kernel_half_what_it_needs_and_the_user_half_the_rest() {
    const PAGE: u64 = 4096;
    const ROOTS: u64 = 64 * PAGE;
    for (installed, sized) in [(8, false), (12, true), (16, true), (64, true)] {
        let sizes = staged(free(installed), 8, 8).unwrap();
        let shadow = sizes.pool / 8 / PAGE * PAGE - ROOTS;
        let upper = upper_half(shadow, sizes.guest, PAGE);
        let lower = shadow - upper;
        let (lower_wanted, upper_wanted) = pool_halves(sizes.guest);
        assert!(upper.is_multiple_of(PAGE));
        assert!(upper <= upper_wanted, "{installed} GiB");
        if sized {
            // Both sizes, less the roots and the pool's 2 MiB rounding.
            assert!(upper + ROOTS + 2 * MIB >= upper_wanted, "{installed} GiB");
            assert!(lower + ROOTS + 2 * MIB >= lower_wanted, "{installed} GiB");
        } else {
            // Short of both: each the part's share in their ratio.
            let ratio = |half: u64| half as f64 / (lower_wanted + upper_wanted) as f64;
            let share = |bytes: u64| bytes as f64 / shadow as f64;
            assert!(
                (share(upper) - ratio(upper_wanted)).abs() < 0.01,
                "{installed} GiB"
            );
            assert!(lower > upper, "{installed} GiB");
        }
    }
    // The 16 GiB host's kernel half: 32 MiB and a MiB per GiB of its
    // 9.7 GiB guest.
    let sizes = staged(free(16), 8, 8).unwrap();
    let upper = upper_half(sizes.pool / 8 / 4096 * 4096 - ROOTS, sizes.guest, PAGE);
    assert!((41..=42).contains(&(upper / MIB)));
    // A tiny pool's halves never go below a page each.
    assert_eq!(upper_half(2 * PAGE, 64 * GIB, PAGE), PAGE);
}

/// The code budget leaves the guest, the pool and the total as they were,
/// keeps the window, its records and the code kept beside it at their old
/// sum, and gives the window all of it but a thirty-second of the old heap,
/// up to the most a window takes.
#[test]
fn the_window_takes_the_code_budget_first_and_the_guest_keeps_its_dram() {
    for installed in [8, 12, 16, 24, 32, 48, 64, 128] {
        for runners in [2, 4, 8, 16] {
            let free = free(installed);
            let (Ok(before), Ok(after)) = (
                staged(free, runners, runners),
                sizes(free, runners, runners, GpuMemory::Own),
            ) else {
                continue;
            };
            let name = alloc::format!("{installed} GiB, {runners} PEs");
            assert_eq!(
                (after.guest, after.pool),
                (before.guest, before.pool),
                "{name}"
            );
            assert_eq!(
                after.heap + after.code.bytes + after.pool + after.guest,
                free,
                "{name}"
            );
            assert_eq!(
                2 * after.code.window + after.kept,
                2 * before.code.window + kept_share(before.heap),
                "{name}"
            );
            assert!(after.code.window >= before.code.window, "{name}");
            assert!(after.code.window <= MAX_WINDOW, "{name}");
            assert!(after.code.window.is_multiple_of(CODE_ALIGNMENT), "{name}");
            assert!(after.kept >= kept_floor(before.heap), "{name}");
            if after.code.window < MAX_WINDOW {
                assert!(
                    after.kept < kept_floor(before.heap) + 2 * CODE_ALIGNMENT,
                    "{name}"
                );
            }
        }
    }
}

/// Heap, code, pool, guest and GPU share MiB for hosts whose Metal device is
/// an integrated GPU, at 8 PEs:
/// - the 8 GiB VM (`HOST MEMORY free=7354M`) and an 8 GiB host keep the
///   guest's floor and give the GPU what is left above it, 780 and 1362 MiB,
///   short of [`GPU_FLOOR`];
/// - the 12 GiB VM of the AMD port's first run (`free=10842M heap=3300M
///   code=688M pool=710M guest=6144M`, where the heap ran out holding the
///   GPU's pages) gives it a quarter, 2.6 GiB, beside its 512 MiB
///   carve-out; its heap is that of a host with 8.1 GiB free, the heap's
///   floor. A 16 GiB VM's heap peaked at 4482 MiB with 2058 MiB of driver
///   heaps in a session of seven app launches, so its own part held 2.4
///   GiB, or up to 2.9 GiB where the carve-out held some of the driver's
///   buffers;
/// - 16 GiB hosts give it a quarter and the guest its room, 32 GiB ones
///   the ceiling's 6 GiB; the heap grows toward its target with what is
///   left.
#[test]
fn integrated_gpu_hosts_split_as_expected() {
    let hosts = [7354 * MIB, free(8), 10842 * MIB, free(16), free(32)];
    let split: alloc::vec::Vec<_> = hosts
        .iter()
        .map(|&free| {
            let sizes = sizes(free, 8, 8, GpuMemory::Shared).unwrap();
            [
                sizes.heap,
                sizes.code.bytes,
                sizes.pool,
                sizes.guest,
                sizes.gpu,
            ]
            .map(|b| b / MIB)
        })
        .collect();
    // After the code budget ([`code_budget`]), which moves heap bytes into
    // the window and leaves the pool, the guest and the GPU's share as
    // gpu/intel planned them before main's budget.
    assert_eq!(
        split,
        [
            [2592, 528, 382, 3072, 780],
            [2592, 528, 382, 3072, 1362],
            [2672, 640, 534, 4286, 2710],
            [4106, 944, 710, 6144, 3968],
            [4944, 1856, 850, 17950, 6144],
        ]
    );
    // The same hosts with a GPU of its own give it nothing.
    for free in hosts {
        assert_eq!(sizes(free, 8, 8, GpuMemory::Own).unwrap().gpu, 0);
    }
}

/// On every host an integrated GPU takes a quarter within its bounds, the
/// parts are sized as on a host with that much less, and the share is short
/// of its target only where more would put the guest under its floor.
#[test]
fn an_integrated_gpus_share_comes_beside_the_parts() {
    for runners in [2, 4, 8, 16, 24] {
        for free in (6 * GIB..140 * GIB).step_by(173 * MIB as usize) {
            let Ok(shared) = sizes(free, runners, runners, GpuMemory::Shared) else {
                continue;
            };
            let gpu = shared.gpu;
            assert!((GPU_LEAST..=GPU_CEILING).contains(&gpu), "{runners} {free}");
            assert!(gpu.is_multiple_of(ALIGNMENT));
            assert!(shared.guest >= GUEST_FLOOR);
            assert_eq!(
                shared.heap + shared.code.bytes + shared.pool + shared.guest + gpu,
                free
            );
            let rest = sizes(free - gpu, runners, runners, GpuMemory::Own).unwrap();
            assert_eq!(Sizes { gpu, ..rest }, shared, "{runners} {free}");
            let target = (free / GPU_SHARE / ALIGNMENT * ALIGNMENT).clamp(GPU_FLOOR, GPU_CEILING);
            assert!(gpu <= target);
            if gpu < target {
                let more = estimate(free - gpu - ALIGNMENT, runners, runners).unwrap();
                assert!(more.guest < GUEST_FLOOR, "{runners} {free}");
            }
        }
    }
    assert_eq!(gpu_target(free(128)), GPU_CEILING);
    // A 24 GB PC's quarter is under the ceiling, a 32 GB PC's over it.
    assert_eq!(gpu_target(free(24)), 5952 * MIB);
    assert_eq!(gpu_target(free(32)), 6 * GIB);
}

/// A host that cannot give an integrated GPU its least share beside the
/// guest's floor is refused, saying how much it needs, as one short of the
/// guest's floor is; it needs a little more than with a discrete GPU.
#[test]
fn a_host_short_of_an_integrated_gpus_least_share_is_refused() {
    let needed = (6000..8000)
        .map(|mib| mib * MIB)
        .find(|&free| sizes(free, 8, 8, GpuMemory::Shared).is_ok())
        .unwrap();
    assert_eq!(
        sizes(needed, 8, 8, GpuMemory::Shared).unwrap().gpu,
        GPU_LEAST
    );
    let own = (6000..8000)
        .map(|mib| mib * MIB)
        .find(|&free| sizes(free, 8, 8, GpuMemory::Own).is_ok())
        .unwrap();
    assert!(needed > own && needed - own <= GPU_LEAST + ALIGNMENT * 8);
    let refusal = sizes(6 * GIB, 8, 8, GpuMemory::Shared).unwrap_err();
    assert_eq!(
        refusal.to_string(),
        "this PC has 6.0 GB of RAM free; Stambha needs at least 7 GB free: 3 GB for macOS \
         and the rest for its own memory and the graphics built into the processor"
    );
}

/// The pack never takes from an integrated GPU's share: what it leaves still
/// gives the GPU its whole target.
#[test]
fn the_pack_leaves_an_integrated_gpu_its_share() {
    for free in [free(8), 10842 * MIB + 554 * MIB, free(16), free(32)] {
        let budget = pack_budget(free, 8, 8, GpuMemory::Shared);
        assert!(budget <= pack_budget(free, 8, 8, GpuMemory::Own));
        if budget != 0 {
            let left = free - budget - PACK_MARGIN;
            let sizes = sizes(left, 8, 8, GpuMemory::Shared).unwrap();
            assert_eq!(sizes.gpu, gpu_target(left), "{free}");
        }
    }
}

/// An integrated GPU that only shows the display beside a drawing discrete
/// GPU adds its pages' part to the heap, as a host with that much less would
/// size the rest, and bounds nothing; a host too small for both keeps the
/// guest's floor and gives it none.
#[test]
fn a_display_only_integrated_gpu_adds_its_pages_to_the_heap() {
    for free in [7354 * MIB, free(8), 10842 * MIB, free(16), free(32)] {
        let display = sizes(free, 8, 8, GpuMemory::Display).unwrap();
        match display.gpu {
            DISPLAY_SHARE => {
                let rest = sizes(free - DISPLAY_SHARE, 8, 8, GpuMemory::Own).unwrap();
                assert_eq!(
                    Sizes {
                        gpu: DISPLAY_SHARE,
                        ..rest
                    },
                    display,
                    "{free}"
                );
            }
            gpu => {
                assert_eq!(gpu, 0, "{free}");
                assert_eq!(display, sizes(free, 8, 8, GpuMemory::Own).unwrap());
            }
        }
    }
    // The 12 GiB VM's plan beside a drawing discrete GPU.
    let display = sizes(10842 * MIB, 8, 8, GpuMemory::Display).unwrap();
    // After the code budget ([`code_budget`]), which moves heap bytes into
    // the window and leaves the pool, the guest and the GPU's share as
    // gpu/intel planned them before main's budget.
    assert_eq!(
        [display.heap, display.guest, display.gpu].map(|b| b / MIB),
        [2932, 6144, 256]
    );
    assert!(!GpuMemory::Display.limits_pages());
    assert!(!GpuMemory::Own.limits_pages());
    assert!(GpuMemory::Shared.limits_pages());
}

/// The plan's line states the rule it chose, with the page bound and the
/// aperture's tables.
#[test]
fn the_plans_line_states_its_rule() {
    let display = Sizes {
        heap: 3060 * MIB,
        gpu: DISPLAY_SHARE,
        ..sizes(10842 * MIB, 8, 8, GpuMemory::Own).unwrap()
    };
    let bounded = |memory| GpuPlan {
        memory,
        aperture: 0,
        bounded: true,
        fallback: false,
    };
    assert_eq!(
        bounded(GpuMemory::Display).describe(&display),
        "a discrete GPU draws and the integrated GPU shows the display: the heap takes 256M \
         more for the integrated GPU's driver and scanout; Linux's pages, the discrete GPU's \
         system-memory buffers among them, are at most 892M, what the 3316M heap holds past \
         its own 2424M (at least 384M), TTM's limit the same; should the discrete GPU not \
         start and the integrated one draw, its Metal device works in those 892M"
    );
    let shared = Sizes {
        gpu: 2560 * MIB,
        ..display
    };
    assert!(
        bounded(GpuMemory::Shared)
            .describe(&shared)
            .contains("share of 2560M")
    );
    let own = Sizes {
        heap: 3300 * MIB,
        gpu: 0,
        aperture: 34 * MIB,
        ..display
    };
    assert_eq!(
        bounded(GpuMemory::Own).describe(&own),
        "no integrated GPU starts: Linux's pages, a discrete GPU's system-memory buffers and \
         its evictions from VRAM among them, come from the heap, at most 876M of them, what \
         the 3300M heap holds past its own 2424M (at least 384M); TTM's limit is the same, \
         and an allocation past it fails as the GPU's memory being full; the heap takes 34M \
         more for the page tables of the device-memory apertures drivers map whole"
    );
}

/// Linux's pages are held to the bound only where every GPU that starts has
/// a driver the heap's own need was measured beside: an NVIDIA PC keeps the
/// whole heap as Linux's RAM and TTM's own limit, as before the bound, and
/// says so; an integrated GPU's share holds Linux whatever the drivers.
#[test]
fn a_bound_holds_linux_only_where_its_heap_need_was_measured() {
    for installed in [8, 16, 32] {
        for memory in [GpuMemory::Own, GpuMemory::Display, GpuMemory::Shared] {
            let sizes = sizes(free(installed), 8, 8, memory).unwrap();
            for bounded in [false, true] {
                let plan = GpuPlan {
                    memory,
                    aperture: 0,
                    bounded,
                    fallback: false,
                };
                let held = held_bound(&sizes, plan);
                match (memory, bounded) {
                    (GpuMemory::Shared, _) => assert_eq!(held, Some(sizes.gpu)),
                    (_, true) => assert_eq!(held, Some(page_bound(&sizes, memory))),
                    (_, false) => assert_eq!(held, None, "{installed} {memory:?}"),
                }
            }
        }
    }
    // The plan's line says the pages have no bound of their own, and an
    // integrated GPU that draws in a discrete one's place is budgeted by it.
    let own = sizes(free(16), 8, 8, GpuMemory::Own).unwrap();
    let unbounded = GpuPlan::from(GpuMemory::Own);
    assert!(!unbounded.bounded);
    assert_eq!(
        unbounded.describe(&own),
        "no integrated GPU starts: Linux's pages, a discrete GPU's system-memory buffers and \
         its evictions from VRAM among them, come from the heap with no bound of their own: \
         Linux takes the heap as its RAM and TTM its own limit, half of it, as the heap's own \
         need was not measured beside every driver that starts"
    );
    let display = sizes(free(16), 8, 8, GpuMemory::Display).unwrap();
    assert!(
        GpuPlan::from(GpuMemory::Display)
            .describe(&display)
            .ends_with(&format!(
                "its Metal device budgets its allocations to {}M, what the {}M heap holds past \
                 its own 2424M (at least 384M)",
                page_bound(&display, GpuMemory::Display) >> 20,
                (display.heap + display.gpu) >> 20
            ))
    );
}

/// Where no share is planned, Linux's pages are held to the heap's spare
/// past its own needs, at least [`PAGES_LEAST`], where the plan holds them
/// to it ([`held_bound`]).
#[test]
fn a_discrete_gpus_pages_are_held_to_the_heaps_spare() {
    // The NVIDIA floor heap, at its window: the least.
    let floor = Sizes {
        heap: HEAP_FLOOR,
        gpu: 0,
        ..sizes(free(32), 8, 8, GpuMemory::Own).unwrap()
    };
    assert_eq!(page_bound(&floor, GpuMemory::Own), 392 * MIB);
    let small = Sizes {
        heap: 2720 * MIB,
        ..floor
    };
    assert_eq!(page_bound(&small, GpuMemory::Own), PAGES_LEAST);
    // Every host's plan: the bound leaves the heap at least its floor less
    // the least, and an integrated GPU's share is its own bound.
    for installed in [8, 12, 16, 32, 64, 128] {
        for memory in [GpuMemory::Own, GpuMemory::Display, GpuMemory::Shared] {
            let sizes = sizes(free(installed), 8, 8, memory).unwrap();
            let bound = page_bound(&sizes, memory);
            match memory {
                GpuMemory::Shared => assert_eq!(bound, sizes.gpu),
                _ => {
                    assert!(bound >= PAGES_LEAST, "{installed} {memory:?}");
                    assert!(
                        sizes.heap + sizes.gpu - bound >= HEAP_OWN.min(sizes.heap - PAGES_LEAST),
                        "{installed} {memory:?}"
                    );
                }
            }
        }
    }
}

/// The hosts the window was too small on: an 8 GiB PC, the 12 GiB test VM
/// and a 16 GiB PC with 8 PEs, from what each held before.
#[test]
fn small_hosts_move_their_kept_code_into_the_window() {
    for (free, window, heap, kept) in [
        // From 496 MiB of window and 2800 MiB of heap (394 of it kept code and decoded records).
        (free(8), 624, 2672, 137),
        // The 12 GiB VM with 10808 MiB free: from 672, 3266 and 459.
        (10808 * MIB, 816, 3122, 171),
        // From 992, 4576 and 643.
        (free(16), 1200, 4368, 227),
        // What the 12 GiB VM's parts are sized from beside an integrated
        // GPU's 3280 MiB share and 2 MiB aperture (11528 MiB free with the
        // pack's 720 MiB lent to the share): from 512, 2816 and 396.
        (8246 * MIB, 640, 2688, 140),
    ] {
        let sizes = sizes(free, 8, 8, GpuMemory::Own).unwrap();
        assert_eq!(
            [sizes.code.window, sizes.heap, sizes.kept].map(|bytes| bytes / MIB),
            [window, heap, kept],
            "{free}"
        );
    }
}

/// `--code-window` trades the window and its block records (a heap byte per
/// window byte) with the guest: on 8, 16,
/// 32 and 64 GiB hosts the window the option names, or where the guest's
/// floor leaves too little room for it, the largest whole step that keeps
/// the floor. The pool and the kept code stay, and the parts still add up to
/// the free RAM.
#[test]
fn a_chosen_window_trades_with_the_guest_down_to_its_floor() {
    for (installed, sized, requested, chosen) in [
        // The 8 GiB host's guest (4112 MiB) has 1040 MiB above its floor:
        // 512 MiB more window and 512 MiB of records.
        (8, 624, 2048, 1136),
        (8, 624, 512, 512),
        (16, 1200, 2048, 2048),
        (16, 1200, 768, 768),
        (32, 2048, 2048, 2048),
        (32, 2048, 1024, 1024),
        (64, 2048, 2048, 2048),
        (64, 2048, 64, 64),
    ] {
        let name = alloc::format!("{installed} GiB, {requested} MiB");
        let free = free(installed);
        let before = sizes(free, 8, 8, GpuMemory::Own).unwrap();
        assert_eq!(before.code.window, sized * MIB, "{name}");
        let after = with_window(before, requested * MIB);
        assert_eq!(after.code.window, chosen * MIB, "{name}");
        let grown = |after: u64, before: u64| after as i64 - before as i64;
        let moved = grown(after.code.window, before.code.window);
        assert_eq!(grown(after.code.bytes, before.code.bytes), moved, "{name}");
        assert_eq!(grown(after.heap, before.heap), moved, "{name}");
        assert_eq!(grown(after.guest, before.guest), -2 * moved, "{name}");
        assert_eq!(
            (after.pool, after.kept),
            (before.pool, before.kept),
            "{name}"
        );
        assert_eq!(after.code.parts, before.code.parts, "{name}");
        assert_eq!(
            after.heap + after.code.bytes + after.pool + after.guest,
            free,
            "{name}"
        );
        assert!(after.guest >= GUEST_FLOOR, "{name}");
        if chosen < requested {
            let more = after.guest - 2 * CODE_ALIGNMENT;
            assert!(more < GUEST_FLOOR, "{name}: a step more would fit");
        }
        // The window the sizing chose changes nothing.
        assert_eq!(with_window(before, before.code.window), before, "{name}");
    }
}

/// A pack read on demand, its merges too, holds its indexes alone; the
/// room it leaves goes to the window up to the knee, then half to the
/// window up to [`SHARED_PER_RUNNER`] and half to the guest, then all to
/// the guest.
#[test]
fn a_pack_read_on_demand_splits_its_room_between_the_window_and_the_guest() {
    // The indexes of a whole footprint's pack: 175 thousand records.
    const INDEX: u64 = 9 * MIB;
    for gib in [8, 12, 16, 32] {
        let free = free(gib);
        let budget = pack_budget(free, 8, 8, GpuMemory::Own);
        let before = sizes(free - budget - PACK_MARGIN, 8, 8, GpuMemory::Own).unwrap();
        let held = INDEX;
        let room = budget - held;
        let after = sizes_with_room(free - held - PACK_MARGIN, 8, 8, room, GpuMemory::Own).unwrap();
        std::println!(
            "ROOM {gib} GiB: room {}M window {}M -> {}M guest {}M -> {}M",
            room / MIB,
            before.code.window / MIB,
            after.code.window / MIB,
            before.guest / MIB,
            after.guest / MIB
        );
        let knee = 8 * KNEE_PER_RUNNER;
        let top = 8 * SHARED_PER_RUNNER;
        let grown = after.code.window - before.code.window;
        assert_eq!(grown % CODE_ALIGNMENT, 0);
        assert!(after.code.window <= before.code.window.max(top));
        // Up to the knee the window takes the room; past it, half.
        let to_knee = knee.saturating_sub(before.code.window);
        let most = match room / 2 {
            half if half <= to_knee => half,
            half => to_knee + (half - to_knee) / 2,
        };
        assert!(grown <= most, "{gib} GiB");
        assert!(
            grown + CODE_ALIGNMENT > most.min(top.saturating_sub(before.code.window)),
            "{gib} GiB"
        );
        // The guest gets the rest, never less than it had.
        assert_eq!(after.guest, before.guest + room - 2 * grown);
        assert!(after.guest >= before.guest);
        assert_eq!(after.heap, before.heap + grown);
        assert_eq!((after.pool, after.kept), (before.pool, before.kept));
    }
    // No room, no change.
    let free = free(12);
    assert_eq!(
        sizes_with_room(free, 8, 8, 0, GpuMemory::Own).unwrap(),
        sizes(free, 8, 8, GpuMemory::Own).unwrap()
    );
}

/// A driver that maps a whole device-memory aperture (amdgpu's visible VRAM,
/// xe's LMEMBAR) makes the heap that much bigger for its 4 KiB page tables,
/// and the guest that much smaller; nothing else moves.
#[test]
fn an_apertures_page_tables_grow_the_heap() {
    assert_eq!(aperture_tables(256 * MIB), 2 * MIB);
    assert_eq!(aperture_tables(16 * GIB), 34 * MIB);
    assert_eq!(aperture_tables(24 * GIB), 50 * MIB);
    for installed in [8, 16, 32] {
        for memory in [GpuMemory::Own, GpuMemory::Display, GpuMemory::Shared] {
            let plain = sizes(free(installed), 8, 8, memory).unwrap();
            let plan = GpuPlan {
                memory,
                aperture: aperture_tables(16 * GIB),
                bounded: true,
                fallback: false,
            };
            let grown = sizes(free(installed) + plan.aperture, 8, 8, plan).unwrap();
            assert_eq!(
                Sizes {
                    aperture: 0,
                    ..grown
                },
                plain,
                "{installed} {memory:?}"
            );
            assert_eq!(page_bound(&grown, memory), page_bound(&plain, memory));
        }
    }
}

/// What an integrated GPU that draws leaves the guest, by host.
#[test]
fn an_integrated_gpus_share_leaves_the_guest() {
    let split = |free: u64| {
        let sizes = sizes(free, 8, 8, GpuMemory::Shared).unwrap();
        [sizes.heap, sizes.gpu, sizes.guest].map(|bytes| bytes / MIB)
    };
    let rows = [
        7354 * MIB,
        free(8),
        10854 * MIB,
        free(12),
        free(16),
        free(32),
    ]
    .map(split);
    // heap, share, guest (MiB): the 8 GiB VM and host keep the guest's
    // floor and give the share what is above it; the 12 GiB VM's measured
    // free RAM, a 12 GiB host, 16 and 32 GiB hosts.
    assert_eq!(
        rows,
        // After the code budget ([`code_budget`]): the heap only.
        [
            [2592, 780, 3072],
            [2592, 1362, 3072],
            [2672, 2712, 4294],
            [2720, 2976, 4908],
            [4106, 3968, 6144],
            [4944, 6144, 17950],
        ]
    );
}

/// The PCs whose integrated GPU may draw in the discrete GPU's place: an
/// NVIDIA card beside an AMD or an Intel integrated GPU (nouveau's, amdgpu's
/// and xe's heap need beside them unmeasured: Linux's pages unbounded), and
/// an AMD card beside an AMD integrated GPU (bounded), each with the monitor
/// on the card (the integrated GPU left: no share) and with the panel on the
/// integrated GPU (it shows the display).
fn fallback_pcs() -> [(&'static str, GpuPlan); 6] {
    let plan = |memory, bounded| GpuPlan {
        memory,
        aperture: 0,
        bounded,
        fallback: true,
    };
    [
        (
            "NVIDIA card + AMD iGPU, monitor on the card",
            plan(GpuMemory::Own, false),
        ),
        (
            "NVIDIA card + AMD iGPU, panel on the iGPU",
            plan(GpuMemory::Display, false),
        ),
        (
            "NVIDIA card + Intel iGPU, monitor on the card",
            plan(GpuMemory::Own, false),
        ),
        (
            "NVIDIA card + Intel iGPU, panel on the iGPU",
            plan(GpuMemory::Display, false),
        ),
        (
            "AMD card + AMD iGPU, monitor on the card",
            plan(GpuMemory::Own, true),
        ),
        (
            "AMD card + AMD iGPU, panel on the iGPU",
            plan(GpuMemory::Display, true),
        ),
    ]
}

/// Free RAM of the 8 GiB and 12 GiB VMs, whose heaps sit on their floor,
/// and of 8, 16 and 32 GiB PCs.
fn fallback_hosts() -> [(&'static str, u64); 5] {
    [
        ("8 GiB VM", 7354 * MIB),
        ("8 GiB", free(8)),
        ("12 GiB VM", 10842 * MIB),
        ("16 GiB", free(16)),
        ("32 GiB", free(32)),
    ]
}

/// The pages Linux holds once the discrete GPU failed: after a failed
/// probe, whose pages its devres and the quiesce freed, and after a Metal
/// device that did not open, its driver bound with its firmware's image.
const HELD_AFTER_PROBE: u64 = 64 * MIB;
const HELD_AFTER_METAL: u64 = 160 * MIB;
const OPEN_HELD: u64 = FALLBACK_OPEN;

/// Where an integrated GPU may draw in a discrete GPU's place, the plan
/// makes the heap region hold what it needs past the heap's own, from the
/// guest, as far as its floor allows; once it draws, Linux's pages are held
/// to that bound, so the heap keeps its own need and the GPU's Metal device
/// still has room after its driver's first pages, on every PC and host.
#[test]
fn an_integrated_gpu_that_draws_in_a_discrete_ones_place_keeps_the_heap_its_own() {
    for (pc, plan) in fallback_pcs() {
        for (host, free) in fallback_hosts() {
            let sizes = sizes(free, 8, 8, plan).unwrap();
            let before = sizes_of_plan(
                free,
                GpuPlan {
                    fallback: false,
                    ..plan
                },
            );
            assert!(sizes.guest >= GUEST_FLOOR, "{pc}, {host}");
            // The heap's region only grows, the guest keeping its floor.
            assert!(
                sizes.heap + sizes.fallback >= before.heap && sizes.gpu == before.gpu,
                "{pc}, {host}"
            );
            let bound = page_bound(&sizes, plan.memory);
            let region = sizes.heap + sizes.gpu + sizes.fallback;
            match sizes.guest > GUEST_FLOOR + ALIGNMENT {
                // The guest above its floor gives the whole reserve.
                true => assert!(bound >= FALLBACK_LEAST, "{pc}, {host}: {bound}"),
                false => assert!(bound >= PAGES_LEAST, "{pc}, {host}: {bound}"),
            }
            // The heap keeps its own need past the bound wherever the region
            // holds more than the least bound.
            if region >= HEAP_OWN + PAGES_LEAST {
                assert!(region - bound >= HEAP_OWN, "{pc}, {host}");
            }
            // Linux at the fallback: held to its plan's bound already, or
            // held to it from now on.
            let limit = held_bound(&sizes, plan).unwrap_or(0);
            for held in [HELD_AFTER_PROBE, HELD_AFTER_METAL] {
                let decided = fallback_pages(bound, held, limit);
                assert_eq!(decided.limit(), Some(bound), "{pc}, {host}: {decided:?}");
                match plan.bounded {
                    true => assert!(matches!(decided, FallbackPages::Held { .. })),
                    false => assert!(matches!(decided, FallbackPages::Hold { .. })),
                }
                // The GPU's Metal device tells the guest a working set past
                // its driver's first pages, where the reserve was given.
                let state = stela_drivers::gpu::share::ShareState {
                    held: held + OPEN_HELD,
                    limit: bound,
                };
                if bound >= FALLBACK_LEAST && held == HELD_AFTER_PROBE {
                    assert!(
                        stela_drivers::gpu::share::working_set(state) >= 128 * MIB,
                        "{pc}, {host}"
                    );
                    assert!(!decided.starved(), "{pc}, {host}");
                }
            }
        }
    }
}

fn sizes_of_plan(free: u64, plan: GpuPlan) -> Sizes {
    sizes(free, 8, 8, plan).unwrap()
}

/// What the room costs the guest, by host: nothing on 16 and 32 GiB PCs,
/// whose heaps hold it already; on the small hosts the heap's spare past its
/// own need is brought to 768M, as far as the guest's floor allows. A plan
/// without such a GPU (a release, NVK alone) is unchanged.
#[test]
fn the_room_for_an_integrated_gpu_costs_only_small_hosts_guest_ram() {
    let cost = |memory, free: u64| {
        let plan = GpuPlan {
            memory,
            aperture: 0,
            bounded: false,
            fallback: true,
        };
        let with = sizes(free, 8, 8, plan).unwrap();
        let without = sizes(
            free,
            8,
            8,
            GpuPlan {
                fallback: false,
                ..plan
            },
        )
        .unwrap();
        assert_eq!(without.fallback, 0);
        [
            with.fallback,
            without.guest - with.guest,
            page_bound(&with, memory),
        ]
        .map(|b| b / MIB)
    };
    // Room, the guest's cost and the bound (MiB), the monitor on the card
    // and the panel on the integrated GPU: the 8 GiB VM, an 8 GiB PC, the
    // 12 GiB VM, 16 and 32 GiB PCs.
    let rows = fallback_hosts()
        .map(|(_, free)| [cost(GpuMemory::Own, free), cost(GpuMemory::Display, free)]);
    // The code budget ([`code_budget`]) leaves a smaller heap, so the room
    // is measured against that heap: the small hosts take more of it, and the
    // 12 GiB VM, whose heap held the 768M before the budget, takes 348M of
    // room at no cost to its guest.
    assert_eq!(
        rows,
        [
            [[584, 464, 768], [328, 264, 768]],
            [[568, 420, 768], [312, 220, 768]],
            [[348, 0, 780], [92, 0, 780]],
            [[0, 0, 1944], [0, 0, 2184]],
            [[0, 0, 3592], [0, 0, 3784]],
        ]
    );
}

/// A plan without an integrated GPU that may draw instead, as a release
/// with NVK alone makes on any PC, is the plan before the room: no reserve,
/// the same parts, the same unbounded pages and the same line.
#[test]
fn a_plan_without_such_a_gpu_is_unchanged() {
    for (_, free) in fallback_hosts() {
        let release = sizes(free, 8, 8, GpuPlan::from(GpuMemory::Own)).unwrap();
        assert_eq!(release.fallback, 0);
        assert_eq!(release, sizes(free, 8, 8, GpuMemory::Own).unwrap());
        assert_eq!(held_bound(&release, GpuPlan::from(GpuMemory::Own)), None);
        assert_eq!(
            pack_budget(free, 8, 8, GpuPlan::from(GpuMemory::Own)),
            pack_budget(free, 8, 8, GpuMemory::Own)
        );
    }
    // The NVIDIA release's numbers on the 12 GiB VM and a 16 GiB PC.
    let vm = sizes(10842 * MIB, 8, 8, GpuMemory::Own).unwrap();
    let pc = sizes(free(16), 8, 8, GpuMemory::Own).unwrap();
    assert_eq!(
        [
            vm.heap,
            vm.guest,
            pc.heap,
            pc.guest,
            page_bound(&vm, GpuMemory::Own)
        ]
        .map(|b| b / MIB),
        // After the code budget, as main sizes them
        // (`small_hosts_move_their_kept_code_into_the_window`).
        [3156, 6144, 4368, 9538, 732]
    );
}

/// At the floor heap, where the guest's floor leaves no room: the bound is
/// the least, an integrated GPU that falls back after a failed probe draws
/// in it with a small budget, said on the screen; one that would find less
/// than its driver needs to start is refused, so the heap never stops.
#[test]
fn at_the_floor_heap_a_fallback_draws_small_or_is_refused() {
    let floor = Sizes {
        heap: HEAP_FLOOR,
        gpu: 0,
        fallback: 0,
        ..sizes(free(32), 8, 8, GpuMemory::Own).unwrap()
    };
    let bound = page_bound(&floor, GpuMemory::Own);
    assert_eq!(bound, 392 * MIB);
    let probe = fallback_pages(bound, HELD_AFTER_PROBE, 0);
    assert_eq!(
        probe,
        FallbackPages::Hold {
            limit: bound,
            room: 328 * MIB
        }
    );
    assert!(probe.starved());
    assert_eq!(
        fallback_pages(bound, HELD_AFTER_METAL, 0),
        FallbackPages::Short {
            held: HELD_AFTER_METAL,
            bound
        }
    );
    // A plan that held Linux already: the same rule over its limit.
    assert_eq!(
        fallback_pages(bound, HELD_AFTER_PROBE, bound),
        FallbackPages::Held {
            limit: bound,
            room: 328 * MIB
        }
    );
    // With the room the plan keeps where the guest has it.
    let roomy = Sizes {
        fallback: 376 * MIB,
        ..floor
    };
    assert_eq!(page_bound(&roomy, GpuMemory::Own), FALLBACK_LEAST);
    assert!(!fallback_pages(FALLBACK_LEAST, HELD_AFTER_PROBE, 0).starved());
    // An integrated GPU started already draws whatever is left; Linux is
    // held where it holds no more than the bound.
    assert_eq!(
        drawing_pages(bound, HELD_AFTER_METAL, 0),
        FallbackPages::Hold {
            limit: bound,
            room: 232 * MIB
        }
    );
    assert_eq!(
        drawing_pages(bound, 400 * MIB, 0),
        FallbackPages::Over {
            held: 400 * MIB,
            bound
        }
    );
    assert_eq!(
        drawing_pages(bound, 400 * MIB, 512 * MIB).limit(),
        Some(512 * MIB)
    );
    // The lines say each.
    assert!(
        probe.describe().ends_with(
            "328M of them free, little past the 480M its driver holds as its Metal device \
                 opens, so some windows may not draw"
        ),
        "{}",
        probe.describe()
    );
    assert!(
        fallback_pages(bound, HELD_AFTER_METAL, 0)
            .describe()
            .starts_with(
                "not started in place of a GPU that could not draw: Linux holds 160M of the 392M"
            )
    );
}

/// An NVIDIA GPU older than Turing with no chip in the firmware catalog is
/// known not to start before the plan, as the GeForce MX330 beside an Ice
/// Lake laptop's UHD Graphics; one the catalog names, a newer one it does
/// not name (its claim reads the chip from the GPU) and other makers' GPUs
/// are left to their claims.
#[test]
fn an_nvidia_gpu_before_turing_without_a_recipe_cannot_start() {
    assert!(cannot_start(0x10de, 0x1d16, false).is_some());
    assert!(cannot_start(0x10de, 0x1c8d, false).is_some());
    assert!(cannot_start(0x10de, NVIDIA_TURING_FIRST - 1, false).is_some());
    assert_eq!(cannot_start(0x10de, 0x1f99, true), None);
    assert_eq!(cannot_start(0x10de, 0x2e10, false), None);
    assert_eq!(cannot_start(0x10de, NVIDIA_TURING_FIRST, false), None);
    assert_eq!(cannot_start(0x8086, 0x8a56, false), None);
    assert_eq!(cannot_start(0x1002, 0x1638, false), None);
}

/// With the discrete GPU that cannot start left out, the integrated GPU is
/// planned as the GPU that draws: on a 16 GiB PC its share is at least
/// [`GPU_FLOOR`] and more than the bound it had as the discrete GPU's
/// fallback, which held a UHD Graphics' Metal device to 1605M of 2248M.
#[test]
fn an_integrated_gpu_beside_a_gpu_that_cannot_start_gets_its_full_share() {
    let shared = sizes(free(16), 8, 8, GpuMemory::Shared).unwrap();
    let as_fallback = GpuPlan {
        memory: GpuMemory::Display,
        aperture: 0,
        bounded: false,
        fallback: true,
    };
    let fallback = sizes(free(16), 8, 8, as_fallback).unwrap();
    assert!(shared.gpu >= GPU_FLOOR, "{}", shared.gpu >> 20);
    assert!(
        shared.gpu > page_bound(&fallback, GpuMemory::Display),
        "{} {}",
        shared.gpu >> 20,
        page_bound(&fallback, GpuMemory::Display) >> 20
    );
    assert!(shared.guest >= GUEST_FLOOR);
}

/// The plan's line names the bound an integrated GPU drawing in a discrete
/// GPU's place gets, and what the heap took for it.
#[test]
fn the_plans_line_names_the_room_for_an_integrated_gpu() {
    let plan = GpuPlan {
        memory: GpuMemory::Own,
        aperture: 0,
        bounded: false,
        fallback: true,
    };
    let floor = Sizes {
        heap: HEAP_FLOOR,
        gpu: 0,
        fallback: 376 * MIB,
        aperture: 0,
        ..sizes(free(32), 8, 8, GpuMemory::Own).unwrap()
    };
    assert!(
        plan.describe(&floor).ends_with(
            "; an integrated GPU this image draws with may draw in the discrete GPU's place, \
             Linux's pages then held to 768M, for which the heap takes 376M more, to hold the \
             768M it needs"
        ),
        "{}",
        plan.describe(&floor)
    );
    let short = Sizes {
        fallback: 0,
        ..floor
    };
    assert!(plan.describe(&short).ends_with(
        "Linux's pages then held to 392M, under the 768M it needs, as the heap takes only 0M \
         more and the guest keeps its floor"
    ));
    let roomy = Sizes {
        heap: 4400 * MIB,
        fallback: 0,
        ..floor
    };
    assert!(
        plan.describe(&roomy)
            .ends_with("Linux's pages then held to 1976M")
    );
}

/// What a many-core boot costs the guest: the board's code window and the
/// heap follow the host's RAM, not its PEs, so each PE past 8 takes only
/// its own 2 MiB of code and its share of the pool. A 16 GiB PC keeps
/// macOS 9538 MiB on 8 PEs, 9522 MiB on 16 and 9488 MiB on 24; an 8 GiB PC
/// keeps it above its floor on 24. A host too small for macOS's floor is
/// refused whatever its PE count, by the same shortfall.
#[test]
fn more_pes_take_little_of_the_guest_and_a_host_short_of_its_floor_is_refused() {
    for (installed, runners, guest) in [
        (16, 8, 9538),
        (16, 12, 9530),
        (16, 16, 9522),
        (16, 24, 9488),
        (8, 16, 4096),
        (8, 24, 3824),
    ] {
        let sizes = sizes(free(installed), runners, runners, GpuMemory::Own).unwrap();
        assert_eq!(sizes.guest, guest * MIB, "{installed} GiB, {runners} PEs");
        assert!(sizes.guest >= GUEST_FLOOR);
        assert_eq!(
            sizes.code.window,
            sizes_of_window(installed),
            "{installed} GiB, {runners} PEs"
        );
    }
    for runners in [8, 16, 24] {
        let refusal = sizes(free(6), runners, runners, GpuMemory::Own)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("Stambha needs at least"),
            "{runners}: {refusal}"
        );
        assert!(refusal.contains("3 GB for macOS"), "{runners}: {refusal}");
    }
}

/// The window [`more_pes_take_little_of_the_guest_and_a_host_short_of_its_floor_is_refused`]
/// finds at every PE count of an `installed` GiB host.
fn sizes_of_window(installed: u64) -> u64 {
    match installed {
        8 => 624 * MIB,
        16 => 1200 * MIB,
        _ => unreachable!(),
    }
}

/// What the Metal device of an integrated GPU works in as it opens, Linux
/// holding [`FALLBACK_OPEN`] of the share (`share::working_set`), with the
/// guest and the heap beside it, MiB, at 8 PEs. A 16 GB PC with a 512 MiB
/// carve-out (`HOST MEMORY free=14842M`) sat on the floor's share at a
/// sixth and told the guest 1534 MiB, which Setup's Liquid Glass UI ran out
/// of at 1527 MiB held; a 32 GB PC (`free=30084M`, 5014 MiB at a sixth)
/// got through Setup and the desktop at a 2.9 GiB peak. A quarter gives the
/// 16 GB PCs 2.4 and 2.6 GiB, their guests keep [`GUEST_ROOM`] and their
/// heaps stay 990 MiB or more past [`HEAP_OWN`]; 12 GB PCs take a little of
/// their guests, and 8 GB PCs, whose share is what the guest's floor
/// leaves, are as they were. 32 GB PCs stop at the ceiling's 6 GiB, which
/// tells Metal 4.1 GiB, where a quarter (7520 and 7936 MiB) took 1.2 and
/// 1.5 GiB more from their guests.
#[test]
fn a_16_gb_pcs_metal_device_works_in_a_quarter_of_its_ram() {
    let rows = [
        7354 * MIB,
        free(8),
        10854 * MIB,
        free(12),
        14842 * MIB,
        free(16),
        30084 * MIB,
        free(32),
    ]
    .map(|free| {
        let sizes = sizes(free, 8, 8, GpuMemory::Shared).unwrap();
        let metal = stela_drivers::gpu::share::working_set(stela_drivers::gpu::share::ShareState {
            held: FALLBACK_OPEN,
            limit: sizes.gpu,
        });
        [sizes.heap, sizes.guest, sizes.gpu, metal].map(|bytes| bytes / MIB)
    });
    // heap, guest, share, Metal's working set.
    assert_eq!(
        rows,
        [
            [2592, 3072, 780, 188],
            [2592, 3072, 1362, 637],
            [2672, 4294, 2712, 1650],
            [2720, 4908, 2976, 1848],
            [3414, 6144, 3710, 2398],
            [4106, 6144, 3968, 2592],
            [4848, 16532, 6144, 4224],
            [4944, 17950, 6144, 4224],
        ]
    );
    for [heap, guest, _, _] in &rows[4..] {
        assert!(*heap >= (HEAP_OWN + 960 * MIB) / MIB && *guest >= GUEST_ROOM / MIB);
    }
}
