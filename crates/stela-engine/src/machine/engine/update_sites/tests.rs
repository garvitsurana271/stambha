//! The update sites on a machine at EL0 with 4 KiB stage-1 pages. Only
//! made-up code and data: the sites here are each test's own.
use super::super::tests::{BASE, FakeHost, machine};
use super::code::{Fields, PACIBSP};
use super::factory_data::{Clear, Function, PAGE_IN_CAP, PAGE_INS};
use super::*;
use crate::machine::exception::Pstate;

type M = Machine<FakeHost, NoDevices>;

/// The RAM the machine has, mapped by 4 KiB pages from BASE.
const RAM: usize = 0x40000;
const L1: u64 = BASE + 0x3d000;
const L2: u64 = BASE + 0x3e000;
const L3: u64 = BASE + 0x3f000;
const VECTORS: u64 = BASE + 0x1000;
/// Pages EL0 may read and write; the rest it may read and execute.
const DATA: core::ops::Range<u64> = 0x20..0x3c;
/// A site's function: 0x200 bytes across pages 7 and 8, its `retab` its last
/// word.
const FUNCTION: u64 = BASE + 0x7f00;
const BYTES: u64 = 0x200;
const SITE: u64 = FUNCTION + BYTES - 4;
/// Its caller, and where that is returned to.
const CALLER: u64 = BASE + 0x9000;
const RETURN: u64 = CALLER + 8;
const STACK: u64 = BASE + 0x2_4000;
const NOP: u32 = 0xd503_201f;

fn put(machine: &mut M, address: u64, bytes: &[u8]) {
    let at = (address - BASE) as usize;
    machine.host.ram[at..at + bytes.len()].copy_from_slice(bytes);
}

fn put_words(machine: &mut M, address: u64, words: &[u32]) {
    put(machine, address, &bytes(words));
}

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn read<const N: usize>(machine: &M, address: u64) -> [u8; N] {
    let at = (address - BASE) as usize;
    machine.host.ram[at..at + N].try_into().unwrap()
}

/// Page `page`'s stage-1 descriptor: mapped (`Some(access flag)`) or not.
fn map(machine: &mut M, page: u64, mapped: Option<bool>) {
    let access = if DATA.contains(&page) { 1 } else { 3 };
    let descriptor = match mapped {
        Some(flag) => (BASE + page * 0x1000) | u64::from(flag) << 10 | 3 << 8 | access << 6 | 0b11,
        None => 0,
    };
    put(machine, L3 + page * 8, &descriptor.to_le_bytes());
    machine.translations_changed();
}

/// `bl` at `from` to `to`.
fn bl(from: u64, to: u64) -> u32 {
    0x9400_0000 | (to.wrapping_sub(from) / 4) as u32 & 0x03ff_ffff
}

/// The function: `pacibsp`, a GOT load, numbered `movz`s, a call and an
/// epilogue.
fn function() -> Vec<u32> {
    let count = (BYTES / 4) as usize;
    let mut words: Vec<u32> = (0..count as u32).map(|at| 0xd280_0009 | at << 5).collect();
    words[0] = PACIBSP;
    words[1] = 0x9000_0008;
    words[2] = 0xf940_0109;
    words[count - 4] = 0x9400_0123;
    words[count - 3] = 0xa8c1_7bfd;
    words[count - 2] = 0xaa13_03e0;
    words[count - 1] = RETAB;
    words
}

/// The last 48 bytes of [`function`].
fn ending() -> Ending {
    let words = function();
    Ending::of(&bytes(&words[words.len() - 12..]), Fields::Placed)
}

/// A machine at EL0 at the `retab` of [`function`], every page of its RAM
/// mapped, `caller` before [`RETURN`] and `after` there. No option is on.
fn user(caller: [u32; 2], after: u32) -> M {
    let mut machine = machine(&[]);
    machine.host.ram.resize(RAM, 0);
    let table = |next: u64| (next | 0b11).to_le_bytes();
    put(&mut machine, L1 + (BASE >> 30) * 8, &table(L2));
    put(&mut machine, L2 + (BASE >> 21 & 0x1ff) * 8, &table(L3));
    for page in 0..(RAM as u64 / 0x1000) {
        map(&mut machine, page, Some(true));
    }
    const TCR: u64 = 25 | 1 << 8 | 1 << 10 | 3 << 12 | 1 << 23 | 5 << 32;
    let registers = &mut machine.cpu.registers;
    registers.set(SystemRegister::TTBR0_EL1, 0, L1);
    registers.set(SystemRegister::TCR_EL1, 0, TCR);
    registers.set(SystemRegister::MAIR_EL1, 0, 0xff);
    let sctlr = registers.get(SystemRegister::SCTLR_EL1, 0) | 1 | 1 << 2;
    registers.set(SystemRegister::SCTLR_EL1, 0, sctlr);
    registers.set(SystemRegister::VBAR_EL1, 0, VECTORS);
    put_words(&mut machine, FUNCTION, &function());
    put_words(&mut machine, CALLER, &[caller[0], caller[1], after]);
    at_el(&mut machine, 0);
    machine
}

/// Put the PE at `el` at the `retab`, about to return to [`RETURN`].
fn at_el(machine: &mut M, el: u8) {
    machine.cpu.set_pstate(Pstate {
        sp: false,
        daif: 0,
        ..Pstate::reset(el)
    });
    machine.sync_regime();
    machine.translations_changed();
    machine.cpu.pc = SITE;
    machine.cpu.state.sp = STACK;
    machine.cpu.state.x[30] = RETURN;
}

/// The PAC exit of `word` at the PC, which every test maps at its own address.
fn pac_exit(machine: &mut M, word: u32) {
    let physical = machine.cpu.pc;
    match machine.update_site(word, physical) {
        Some(step) => step.unwrap(),
        None => machine.pointer_authentication(word).unwrap(),
    }
}

/// Complete the `retab` as its PAC exit does, `x0` set first, and give what
/// `x0` is then: it returned to [`RETURN`] and changed nothing else.
#[track_caller]
fn returned(machine: &mut M, x0: u64) -> u64 {
    machine.cpu.pc = SITE;
    machine.cpu.state.x[0] = x0;
    let before = machine.cpu.state.x;
    pac_exit(machine, RETAB);
    assert_eq!((machine.cpu.pc, machine.cpu.pstate.el), (RETURN, 0));
    assert_eq!(machine.cpu.state.x[1..], before[1..]);
    machine.cpu.state.x[0]
}

/// One line that has `text`, and no other.
#[track_caller]
fn one_line(machine: &mut M, text: &str) {
    let lines = machine.take_update_site_lines();
    assert!(lines.len() == 1 && lines[0].contains(text), "{lines:?}");
}

/// `tbnz w0, #0, …` and `cbz w0, …`.
const TBNZ: u32 = 0x3700_0160;
const CBZ: u32 = 0x3400_0160;

/// A machine whose site is an eAPFS check called as the latch calls it, the
/// option on.
fn eapfs() -> M {
    let mut machine = user([NOP, bl(CALLER + 4, FUNCTION)], TBNZ);
    machine.update_sites.tables.eapfs = Box::leak(Box::new([eapfs::Site {
        build: "test",
        ending: ending(),
    }]));
    machine.set_update_sites(UpdateSites {
        eapfs: true,
        ..Default::default()
    });
    machine
}

/// The block a fetch of `pc` runs, and its instructions.
#[track_caller]
fn fetched(machine: &mut M, pc: u64) -> (usize, u32) {
    machine.cpu.pc = pc;
    let Ok(Fetched::Block(index)) = machine.fetch_block(pc, false) else {
        panic!("{pc:#x}: no block");
    };
    (index, machine.code.blocks[index].instructions.into())
}

#[test]
fn no_block_runs_into_a_site_and_its_own_exits_to_the_engine() {
    let before = SITE - 8;
    let mut machine = eapfs();
    machine.host.store = Some(super::super::stored::tests::MemoryStore::default());
    let offers = |machine: &M| machine.host.store.as_ref().unwrap().offers.len();
    assert_eq!(fetched(&mut machine, before).1, 2);
    let (site, instructions) = fetched(&mut machine, SITE);
    assert_eq!(instructions, 1);
    assert!(machine.code.blocks[site].dynamic_site.is_none());
    let exit = chain::direct_exit(GuestAddress(SITE), ExitKind::PointerAuthentication);
    let code = super::super::tests::installed_code(&mut machine, site, 0, exit.len());
    assert_eq!(code, exit);
    // The page's bytes name neither block.
    assert_eq!(offers(&machine), 0);
    // Reached, the site acts and its `retab` returns.
    machine.cpu.pc = SITE;
    machine.cpu.state.x[0] = 0;
    machine.host.exits.push(NativeExit::Exit {
        next_pc: SITE,
        kind: ExitKind::PointerAuthentication as u64,
    });
    let retired = machine.cpu.retired;
    machine.step().unwrap();
    assert_eq!((machine.cpu.pc, machine.cpu.state.x[0]), (RETURN, 1));
    assert_eq!(machine.cpu.retired, retired + 1);
    one_line(&mut machine, "the Data volume supports eAPFS");
    // Another `retab` in the page completes in its own block, which is stored.
    put_words(&mut machine, BASE + 0x8800, &[NOP, RETAB]);
    let (other, instructions) = fetched(&mut machine, BASE + 0x8800);
    assert_eq!(instructions, 2);
    assert!(machine.code.blocks[other].dynamic_site.is_some());
    assert_eq!(offers(&machine), 1);
}

#[test]
fn with_the_options_off_a_site_is_any_other_code() {
    let mut machine = eapfs();
    machine.set_update_sites(UpdateSites::default());
    let (block, instructions) = fetched(&mut machine, SITE - 8);
    assert_eq!(instructions, 3);
    assert!(machine.code.blocks[block].dynamic_site.is_some());
    assert_eq!(returned(&mut machine, 0), 0);
    assert!(machine.take_update_site_lines().is_empty());
}

#[test]
fn no_superblock_runs_into_a_site() {
    let mut machine = eapfs();
    machine.set_tier2(Some(tier2::Tier2Options {
        check: false,
        threshold: 1,
        check_every: 1,
    }));
    // `tbz w2, #0, 1f; add x5, x5, #1; b 2f; 1: add x7, x7, #1; 2:`, then the
    // rest of the function, whose last word is the site.
    let start = SITE - 11 * 4;
    put_words(
        &mut machine,
        start - 16,
        &[0x3600_0062, 0x9100_04a5, 0x1400_0002, 0x9100_04e7],
    );
    let promoted = |machine: &mut M, pc: u64| {
        let (tier1, _) = fetched(machine, pc);
        machine.tier2_heat(tier1, tier1, false);
        machine.tier2_after_run();
        let (index, instructions) = fetched(machine, pc);
        (machine.code.blocks[index].tier2, instructions)
    };
    // The call three words before the site ends it already; without one it
    // would reach the site.
    put_words(&mut machine, SITE - 12, &[NOP]);
    machine.update_sites.tables.eapfs = Box::leak(Box::new([eapfs::Site {
        build: "test",
        ending: Ending::of(&read::<48>(&machine, SITE - 44), Fields::Placed),
    }]));
    assert_eq!(promoted(&mut machine, start - 16), (true, 4 + 11));
    assert_eq!(promoted(&mut machine, SITE), (false, 1));
    // With the options off it does.
    machine.set_update_sites(UpdateSites::default());
    machine.translations_changed();
    machine.invalidate_code_page(BASE + 0x8000);
    assert_eq!(promoted(&mut machine, start - 16), (true, 4 + 12));
}

#[test]
fn the_eapfs_check_answers_yes_to_the_latch_only() {
    let mut machine = eapfs();
    // The upper bits of `x0` are no part of the answer.
    assert_eq!(returned(&mut machine, 0xbad0_0000_0000_0000), 1);
    one_line(
        &mut machine,
        "the Data volume supports eAPFS (MacUpdateBrain",
    );
    // Once in the log, every time in the guest.
    assert_eq!(returned(&mut machine, 0), 1);
    assert!(machine.take_update_site_lines().is_empty());
    // A yes of its own stays.
    let mut machine = eapfs();
    assert_eq!(returned(&mut machine, 1), 1);
    assert!(machine.take_update_site_lines().is_empty());
    // A caller that does not test the answer as the latch does, and one that
    // called another function.
    for (at, word) in [(RETURN, CBZ), (CALLER + 4, bl(CALLER + 4, FUNCTION + 4))] {
        let mut machine = eapfs();
        put_words(&mut machine, at, &[word]);
        assert_eq!(returned(&mut machine, 0), 0);
        one_line(&mut machine, "a caller of another shape at +0xf0c");
    }
}

/// XNU may take the access flag of a page it wants back, whose code still
/// runs from the ITLB.
#[test]
fn a_site_and_its_caller_are_known_with_their_access_flags_clear() {
    let mut machine = eapfs();
    for page in [SITE, CALLER] {
        map(&mut machine, (page - BASE) >> 12, Some(false));
    }
    assert_eq!(returned(&mut machine, 0), 1);
    one_line(&mut machine, "the Data volume supports eAPFS");
    // Not mapped, the caller is not known, and the log says why.
    let mut machine = eapfs();
    map(&mut machine, (CALLER - BASE) >> 12, None);
    assert_eq!(returned(&mut machine, 0), 0);
    one_line(&mut machine, "at +0xf0c cannot be read");
}

#[test]
fn a_site_is_known_wherever_in_the_guests_page_it_lies() {
    let mut machine = eapfs();
    let code = bytes(&function());
    // Its `retab` first in a 4 KiB page, which is not first in its 16 KiB.
    put(&mut machine, BASE + 0xb004 - BYTES, &code);
    assert!(machine.is_update_site(BASE + 0xb000, RETAB));
    // First in the 16 KiB: what is before it may be anywhere in RAM.
    put(&mut machine, BASE + 0xc004 - BYTES, &code);
    assert!(!machine.is_update_site(BASE + 0xc000, RETAB));
}

#[test]
fn the_kernels_returns_are_no_sites() {
    let mut machine = eapfs();
    at_el(&mut machine, 1);
    machine.cpu.state.x[0] = 0;
    pac_exit(&mut machine, RETAB);
    assert_eq!((machine.cpu.pc, machine.cpu.state.x[0]), (RETURN, 0));
    assert!(machine.take_update_site_lines().is_empty());
}

#[test]
fn a_boolean_is_tested_by_a_tbnz_of_bit_0_of_w0() {
    assert!(eapfs::tests_result_bit(TBNZ));
    // `tbz w0, #0`, `tbnz w0, #1`, `tbnz w1, #0`, `tbnz x0, #32`, `cbz w0`.
    for word in [0x3600_0160, 0x3708_0160, 0x3700_0161, 0xb700_0160, CBZ] {
        assert!(!eapfs::tests_result_bit(word), "{word:#x}");
    }
}

/// XNU's EL0: under HCR_EL2.{E2H,TGE}, its aborts to EL2, returns signed with
/// key B.
fn signing(machine: &mut M) -> u64 {
    const TCR: u64 = 25 | 1 << 8 | 1 << 10 | 3 << 12 | 1 << 23 | 5 << 32;
    let registers = &mut machine.cpu.registers;
    registers.set(SystemRegister::TTBR0_EL2, 0, L1);
    registers.set(SystemRegister::TCR_EL2, 0, TCR);
    registers.set(SystemRegister::MAIR_EL2, 0, 0xff);
    let enable = 1 | 1 << 2 | 1 << 31 | 1 << 30;
    for register in [SystemRegister::SCTLR_EL2, SystemRegister::SCTLR_EL1] {
        let value = registers.get(register, 0) | enable;
        registers.set(register, 0, value);
    }
    registers.set(SystemRegister::VBAR_EL2, 0, VECTORS);
    for (register, value) in [
        (SystemRegister::APIBKeyLo_EL1, 0x0123_4567_89ab_cdef),
        (SystemRegister::APIBKeyHi_EL1, 0xfedc_ba98_7654_3210),
    ] {
        let half = crate::machine::pointer_keys::Register::architectural(register).unwrap();
        machine.cpu.apple.pointer_keys.write(half, value);
    }
    let hcr = 1 << crate::machine::cpu::HCR_API | 1 << 34 | 1 << 27;
    machine.cpu.registers.set(SystemRegister::HCR_EL2, 0, hcr);
    machine.derived_changed();
    at_el(machine, 0);
    let signed = machine
        .pointer_context()
        .unwrap()
        .sign(stela_contracts::pauth::Key::Ib, RETURN, STACK)
        .unwrap();
    assert_ne!(signed, RETURN, "signed");
    machine.cpu.state.x[30] = signed;
    signed
}

#[test]
fn a_sites_return_is_still_authenticated() {
    let mut machine = eapfs();
    let signed = signing(&mut machine);
    assert_eq!(returned(&mut machine, 0), 1);
    // Corrupted, it fails as it would without the site.
    machine.cpu.pc = SITE;
    machine.cpu.state.x[30] = signed ^ 1 << 50;
    pac_exit(&mut machine, RETAB);
    assert_ne!(machine.cpu.pc, RETURN);
}

const FULL: u32 = 1;

/// A machine whose site is a security mode wrapper, its caller's variable at
/// `sp + 0x80` holding `mode`.
fn reduced_security(mode: u32) -> M {
    // `add x0, sp, #0x80`.
    let mut machine = user([0x9102_03e0, bl(CALLER + 4, FUNCTION)], CBZ);
    put(&mut machine, STACK + 0x80, &mode.to_le_bytes());
    machine.update_sites.tables.reduced_security = Box::leak(Box::new([reduced_security::Site {
        build: "test",
        ending: ending(),
    }]));
    machine.set_update_sites(UpdateSites {
        reduced_security: true,
        ..Default::default()
    });
    machine
}

#[test]
fn a_full_security_mode_becomes_reduced_in_the_callers_variable() {
    let mode = |machine: &M| u32::from_le_bytes(read(machine, STACK + 0x80));
    let mut machine = reduced_security(FULL);
    assert_eq!(returned(&mut machine, 0), 0);
    assert_eq!(mode(&machine), 2);
    one_line(&mut machine, "a full security mode became reduced");
    // Another mode, or a failure, stays as reported.
    for (reported, result) in [(0, 0), (2, 0), (3, 0), (FULL, 22)] {
        let mut machine = reduced_security(reported);
        assert_eq!(returned(&mut machine, result), result);
        assert_eq!(mode(&machine), reported);
        assert!(machine.take_update_site_lines().is_empty());
    }
}

#[test]
fn a_security_mode_stays_for_a_caller_not_recognized() {
    // `x0` from another register, and a call of another function.
    for (at, word) in [
        (CALLER, 0x9102_0100),
        (CALLER + 4, bl(CALLER + 4, FUNCTION + 4)),
    ] {
        let mut machine = reduced_security(FULL);
        put_words(&mut machine, at, &[word]);
        assert_eq!(returned(&mut machine, 0), 0);
        assert_eq!(read(&machine, STACK + 0x80), FULL.to_le_bytes());
        one_line(&mut machine, "a caller of another shape");
    }
    // A variable the caller may not write is not written.
    let mut machine = reduced_security(FULL);
    machine.cpu.state.sp = BASE + 0x5000;
    put(&mut machine, BASE + 0x5080, &FULL.to_le_bytes());
    assert_eq!(returned(&mut machine, 0), 0);
    assert_eq!(read(&machine, BASE + 0x5080), FULL.to_le_bytes());
    one_line(&mut machine, "full security stayed");
    let mut machine = reduced_security(FULL);
    map(&mut machine, (CALLER - BASE) >> 12, None);
    assert_eq!(returned(&mut machine, 0), 0);
    one_line(&mut machine, "caller at +0xf0c cannot be read");
}

#[test]
fn a_variable_of_the_frame_decodes_to_its_offset() {
    use super::reduced_security::x0_from_sp;
    assert_eq!(x0_from_sp(0x9100_33e0), Some(0xc));
    assert_eq!(x0_from_sp(0x9100_03e0), Some(0), "mov x0, sp");
    assert_eq!(x0_from_sp(0x9140_07e0), Some(0x1000), "#1, lsl #12");
    // `add x1, sp`, `add sp, sp`, `add x0, x8` and `sub x0, sp`.
    for word in [0x9100_23e1, 0x9101_43ff, 0x9100_3100, 0xd100_33e0] {
        assert_eq!(x0_from_sp(word), None, "{word:#x}");
    }
}

/// The site's function as one that fails without factory data, whose exact
/// ending is known when `known`.
fn failing(clear: Clear, known: bool) -> Function {
    let words = function();
    let tail = bytes(&words[words.len() - 12..]);
    Function {
        image: "test",
        name: "_function",
        bytes: BYTES as u16,
        retab_at: BYTES as u16 - 4,
        digest: super::code::digest(&bytes(&words), Fields::Placed),
        tail: ending(),
        known: match known {
            true => Box::leak(Box::new([Ending::of(&tail, Fields::Exact)])),
            false => &[],
        },
        clear,
    }
}

fn factory_data(functions: Vec<Function>) -> M {
    let mut machine = user([NOP, NOP], NOP);
    machine.update_sites.tables.factory_data = Vec::leak(functions);
    machine.set_update_sites(UpdateSites {
        hide_fdr_failure: true,
        ..Default::default()
    });
    machine
}

/// The page the function's entry is on.
const ENTRY_PAGE: u64 = (FUNCTION - BASE) >> 12;

#[test]
fn a_function_without_factory_data_returns_no_error() {
    for known in [true, false] {
        let mut machine = factory_data(vec![failing(Clear::Result, known)]);
        assert_eq!(returned(&mut machine, 0xbad), 0);
        one_line(&mut machine, "returned no error");
    }
}

#[test]
fn an_error_passed_back_through_a_pointer_is_cleared_wherever_it_is() {
    const OUT: Clear = Clear::OutError { offset: -0x90 };
    let error = 0xdead_u64.to_le_bytes();
    for known in [true, false] {
        // The caller's frame, another's below it, and the heap.
        for at in [STACK + 0x40, BASE + 0x2_0100, STACK + 0x1_4000] {
            let mut machine = factory_data(vec![failing(OUT, known)]);
            put(&mut machine, at, &error);
            put(&mut machine, STACK - 0x90, &at.to_le_bytes());
            assert_eq!(returned(&mut machine, 0xbad), 0xbad);
            assert_eq!(read(&machine, at), [0; 8], "{at:#x}");
            one_line(&mut machine, "returned no error");
        }
        // No pointer: nothing is written.
        let mut machine = factory_data(vec![failing(OUT, known)]);
        let ram = machine.host.ram.clone();
        assert_eq!(returned(&mut machine, 0xbad), 0xbad);
        assert!(machine.host.ram == ram);
        // One that is not aligned, and one the caller may not write.
        for at in [STACK + 0x44, BASE + 0x5000] {
            let mut machine = factory_data(vec![failing(OUT, known)]);
            put(&mut machine, STACK - 0x90, &at.to_le_bytes());
            put(&mut machine, at, &error);
            assert_eq!(returned(&mut machine, 0xbad), 0xbad);
            assert_eq!(read(&machine, at), error);
            one_line(&mut machine, "cannot be read or written");
        }
        // Where the pointer was saved cannot be read.
        let mut machine = factory_data(vec![failing(OUT, known)]);
        machine.cpu.state.sp = STACK;
        map(&mut machine, (STACK - 0x90 - BASE) >> 12, None);
        assert_eq!(returned(&mut machine, 0xbad), 0xbad);
        one_line(&mut machine, "cannot be read or written");
    }
}

#[test]
fn a_function_that_only_ends_the_same_is_left_alone() {
    // A word of its body, and its entry.
    for (at, word) in [(0x40, 0xd280_1239), (0, NOP)] {
        let mut machine = factory_data(vec![failing(Clear::Result, false)]);
        put_words(&mut machine, FUNCTION + at, &[word]);
        assert_eq!(returned(&mut machine, 0xbad), 0xbad);
        one_line(&mut machine, "is another");
    }
    // It is not looked at again for a second, whatever is there then.
    let mut machine = factory_data(vec![failing(Clear::Result, false)]);
    put_words(&mut machine, FUNCTION + 0x40, &[0xd280_1239]);
    assert_eq!(returned(&mut machine, 0xbad), 0xbad);
    put_words(&mut machine, FUNCTION, &function());
    assert_eq!(returned(&mut machine, 0xbad), 0xbad);
    machine.host.now += 2 * machine.profile.counter_frequency;
    assert_eq!(returned(&mut machine, 0xbad), 0);
    // Two functions of the table match it: neither acts.
    let twice = || failing(Clear::Result, false);
    let mut machine = factory_data(vec![twice(), twice()]);
    assert_eq!(returned(&mut machine, 0xbad), 0xbad);
    one_line(&mut machine, "two known functions");
}

#[test]
fn a_known_ending_needs_no_page_but_its_own() {
    let mut machine = factory_data(vec![failing(Clear::Result, true)]);
    map(&mut machine, ENTRY_PAGE, None);
    assert_eq!(returned(&mut machine, 0xbad), 0);
}

/// Come to the `retab` and give whether the guest took a data abort of the
/// function's entry instead of returning, to return to the `retab` after.
fn aborted(machine: &mut M) -> bool {
    machine.cpu.state.x[0] = 0xbad;
    pac_exit(machine, RETAB);
    if machine.cpu.pc == RETURN {
        return false;
    }
    assert_eq!(
        (machine.cpu.pstate.el, machine.cpu.pc),
        (1, VECTORS + 0x400)
    );
    assert_eq!(machine.cpu.read(SystemRegister::FAR_EL1), FUNCTION);
    assert_eq!(machine.cpu.read(SystemRegister::ELR_EL1), SITE);
    let syndrome = machine.cpu.read(SystemRegister::ESR_EL1);
    assert_eq!(syndrome >> 26, 0x24, "a data abort from EL0");
    assert_eq!(syndrome & 1 << 6, 0, "of a read");
    assert_eq!(machine.cpu.state.x[0], 0xbad);
    at_el(machine, 0);
    true
}

#[test]
fn a_reclaimed_page_is_paged_in_by_the_guest_and_the_site_acts() {
    let mut machine = factory_data(vec![failing(Clear::Result, false)]);
    map(&mut machine, ENTRY_PAGE, None);
    assert!(aborted(&mut machine));
    one_line(&mut machine, "the guest pages in");
    map(&mut machine, ENTRY_PAGE, Some(true));
    assert_eq!(returned(&mut machine, 0xbad), 0);
    one_line(&mut machine, "returned no error");
    // One only marked to be reclaimed is still there to be read.
    let mut machine = factory_data(vec![failing(Clear::Result, false)]);
    map(&mut machine, ENTRY_PAGE, Some(false));
    assert_eq!(returned(&mut machine, 0xbad), 0);
}

#[test]
fn a_page_that_never_comes_is_asked_for_a_few_times() {
    let mut machine = factory_data(vec![failing(Clear::Result, false)]);
    map(&mut machine, ENTRY_PAGE, None);
    for _ in 0..PAGE_INS {
        assert!(aborted(&mut machine));
    }
    assert!(!aborted(&mut machine));
    assert_eq!(machine.cpu.state.x[0], 0xbad, "the function's own answer");
    assert!(machine.take_update_site_lines()[1].contains("too often"));
    // Other calls, told by their stacks, have their own, up to a second's.
    let mut given = u32::from(PAGE_INS);
    for call in 1..=2 * u64::from(PAGE_IN_CAP) {
        at_el(&mut machine, 0);
        machine.cpu.state.sp = STACK - 0x100 * call;
        given += u32::from(aborted(&mut machine));
    }
    assert_eq!(given, PAGE_IN_CAP);
    machine.host.now += 2 * machine.profile.counter_frequency;
    at_el(&mut machine, 0);
    assert!(aborted(&mut machine), "a second later");
}

#[test]
fn a_function_is_paged_in_only_where_that_is_safe() {
    // Its error's pointer is below the stack pointer, which a page-in may
    // overwrite.
    let out = Clear::OutError { offset: -0x90 };
    let mut machine = factory_data(vec![failing(out, false)]);
    map(&mut machine, ENTRY_PAGE, None);
    assert!(!aborted(&mut machine));
    one_line(&mut machine, "the pointer to its error");
    // Another function starts in what can be read.
    let mut machine = factory_data(vec![failing(Clear::Result, false)]);
    map(&mut machine, ENTRY_PAGE, None);
    put_words(&mut machine, BASE + 0x8010, &[PACIBSP]);
    assert!(!aborted(&mut machine));
    one_line(&mut machine, "another function");
    // The page maps outside RAM: it does not fault.
    let mut machine = factory_data(vec![failing(Clear::Result, false)]);
    let outside = 0x40_0000_0000u64 | 1 << 10 | 3 << 8 | 3 << 6 | 0b11;
    put(&mut machine, L3 + ENTRY_PAGE * 8, &outside.to_le_bytes());
    machine.translations_changed();
    assert!(!aborted(&mut machine));
    one_line(&mut machine, "not one the guest pages in");
}

/// Where a made-up build has its LocalPolicy chains.
const CHAINS: u64 = BASE + 0x2_8000;

/// Chain `at`: its own certificate function, and other pointers.
fn made_up(at: u64) -> [u8; local_policy::CHAIN_BYTES] {
    let mut chain = [at as u8 + 1; local_policy::CHAIN_BYTES];
    chain[8..16].copy_from_slice(&(SITE - 0x100 * (at + 1)).to_le_bytes());
    chain
}

/// A machine at the call of a callback, `x23` the
/// address of a copy of the build's chain `chain`.
fn local_policy(chain: u64) -> M {
    let mut machine = user([NOP, NOP], NOP);
    put_words(&mut machine, SITE, &[BLRAAZ_X8]);
    let bytes = local_policy::CHAIN_BYTES as u64;
    for at in 0..5 {
        put(&mut machine, CHAINS + at * bytes, &made_up(at));
    }
    put(&mut machine, STACK, &made_up(chain));
    machine.cpu.state.x[23] = STACK;
    let ending = Ending::of(&read::<48>(&machine, SITE - 44), Fields::Exact);
    machine.update_sites.tables.local_policy = local_policy::Known {
        callbacks: Box::leak(Box::new([local_policy::Callback {
            name: "test",
            ending,
        }])),
        // The cache slid by 0x4000.
        builds: Box::leak(Box::new([local_policy::Build {
            name: "test",
            calls: [SITE - 0x4000, 0, 0],
            chains: CHAINS - 0x4000,
        }])),
        certificates: [0x100, 0x200, 0x300],
    };
    machine.set_update_sites(UpdateSites {
        local_policy_trust: true,
        ..Default::default()
    });
    machine
}

#[test]
fn a_callback_of_a_local_policy_chain_answers_success_uncalled() {
    for chain in 0..3 {
        let mut machine = local_policy(chain);
        assert_eq!(fetched(&mut machine, SITE).1, 1);
        machine.cpu.state.x[0] = 0xbad;
        let mut after = machine.cpu.state.x;
        pac_exit(&mut machine, BLRAAZ_X8);
        (after[0], after[30]) = (0, SITE + 4);
        assert_eq!(machine.cpu.state.x, after);
        assert_eq!((machine.cpu.pc, machine.cpu.pstate.el), (SITE + 4, 0));
        one_line(&mut machine, "callback answered success");
    }
}

#[test]
fn a_callback_of_any_other_chain_is_called() {
    // What lies before and after the build's chains, a chain with a byte
    // changed, and one that cannot be read.
    for chain in [3, 4, 9] {
        let mut machine = local_policy(chain);
        machine.cpu.state.x[8] = CALLER;
        pac_exit(&mut machine, BLRAAZ_X8);
        assert_eq!(
            (machine.cpu.pc, machine.cpu.state.x[30]),
            (CALLER, SITE + 4)
        );
        one_line(&mut machine, "for a chain not known");
    }
    let mut machine = local_policy(1);
    put(&mut machine, STACK + 0x37, &[0]);
    assert!(machine.local_policy_site(0).is_none());
    let mut machine = local_policy(1);
    machine.cpu.state.x[23] = 0;
    assert!(machine.local_policy_site(0).is_none());
    // Another chain where the build has a LocalPolicy one, as in a build
    // whose code is the same and whose chains moved.
    let mut machine = local_policy(3);
    put(
        &mut machine,
        CHAINS + local_policy::CHAIN_BYTES as u64,
        &made_up(3),
    );
    assert!(machine.local_policy_site(0).is_none());
    // Not a site: other code before the call, or the option off.
    let mut machine = local_policy(1);
    put_words(&mut machine, SITE - 8, &[NOP]);
    assert!(!machine.is_update_site(SITE, BLRAAZ_X8));
    let mut machine = local_policy(1);
    machine.set_update_sites(UpdateSites::default());
    assert!(!machine.is_update_site(SITE, BLRAAZ_X8));
}
