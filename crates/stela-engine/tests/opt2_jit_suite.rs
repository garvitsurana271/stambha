//! Windows-compatible (and POSIX-compatible) JIT execution verification
//! for Opt 2 (bounded native WFE monitor-spin), Opt 3 (per-key PAC invalidation),
//! Opt 4 (inline non-canonical FEAT_PAuth2 signing across 10,000 differential samples),
//! and Opt 5 (32-entry table_switch runtime loop).
#![cfg(target_arch = "x86_64")]

use core::ffi::c_void;
use core::mem::offset_of;
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};
use stela_compiler::{
    Anchor, GuestAddress, GuestState, Place,
    block::{ExitKind, PointerAuthenticationKey, PointerAuthenticationOperation as Operation},
    x86_64::{
        block_entry,
        chain::ChainControl,
        pinned,
        pointer::{self, Completion, Form, GENERIC_KEY, TAG_WORDS, cipher::Cipher, cipher::Range},
        register_read::{
            Cell, Count, CountState, EventSpin, EventStream, EventWaitPlaces, Written,
            event_wait_thunk, key_write_thunk,
        },
        table_switch::{self, ENTRIES, Entry, Places as SwitchPlaces, Sets, Table, switch_thunk},
    },
};
use stela_contracts::pauth::Key;
use stela_engine::pauth::{Context, Keys, Version};

#[repr(C)]
#[derive(Debug, PartialEq, Eq)]
struct Exit {
    pc: u64,
    kind: u64,
}

struct ExecPage {
    ptr: *mut c_void,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    bytes: usize,
}

impl ExecPage {
    fn new(thunk_code: &[u8]) -> Self {
        let code = pinned::entered(thunk_code);
        let bytes = code.len().next_multiple_of(4096);
        #[cfg(target_os = "windows")]
        unsafe {
            unsafe extern "system" {
                fn VirtualAlloc(a: *const c_void, b: usize, t: u32, p: u32) -> *mut c_void;
                fn VirtualProtect(a: *const c_void, b: usize, p: u32, o: *mut u32) -> i32;
            }
            let ptr = VirtualAlloc(core::ptr::null(), bytes, 0x1000 | 0x2000, 0x04);
            assert!(!ptr.is_null());
            core::ptr::copy_nonoverlapping(code.as_ptr(), ptr.cast(), code.len());
            let mut old = 0u32;
            assert_ne!(VirtualProtect(ptr, bytes, 0x20, &mut old), 0);
            Self { ptr, bytes }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        unsafe {
            unsafe extern "C" {
                fn mmap(a: *mut c_void, b: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut c_void;
                fn mprotect(a: *mut c_void, b: usize, p: i32) -> i32;
            }
            #[cfg(target_os = "macos")]
            const MAP_ANON: i32 = 0x1000;
            #[cfg(target_os = "linux")]
            const MAP_ANON: i32 = 0x20;
            let ptr = mmap(core::ptr::null_mut(), bytes, 3, 2 | MAP_ANON, -1, 0);
            assert_ne!(ptr as usize, usize::MAX);
            core::ptr::copy_nonoverlapping(code.as_ptr(), ptr.cast(), code.len());
            assert_eq!(mprotect(ptr, bytes, 5), 0);
            Self { ptr, bytes }
        }
    }

    fn run(&self, state: &mut GuestState) -> Exit {
        let ret = unsafe { block_entry::enter(self.ptr.cast(), state, 0, 0) };
        Exit {
            pc: ret as u64,
            kind: (ret >> 64) as u64,
        }
    }
}

impl Drop for ExecPage {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        unsafe {
            unsafe extern "system" {
                fn VirtualFree(a: *mut c_void, b: usize, t: u32) -> i32;
            }
            assert_ne!(VirtualFree(self.ptr, 0, 0x8000), 0);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        unsafe {
            unsafe extern "C" {
                fn munmap(a: *mut c_void, b: usize) -> i32;
            }
            let _ = self.bytes;
            assert_eq!(munmap(self.ptr, self.bytes), 0);
        }
    }
}

#[test]
fn opt2_bounded_wfe_monitor_spin_executes_natively_and_caps_at_16() {
    #[repr(C)]
    #[derive(Default)]
    struct Waits {
        events: Cell,
        waits: Cell,
        monitor: u64,
        lines_until: u64,
        spin: EventSpin,
        stream: EventStream,
    }
    const PC: GuestAddress = GuestAddress(0x4000);
    let place = |offset: usize| Place::new(Anchor::Mirrors, offset);
    let places = EventWaitPlaces {
        events: place(offset_of!(Waits, events)),
        waits: place(offset_of!(Waits, waits)),
        monitor: place(offset_of!(Waits, monitor)),
        control: Place::new(Anchor::Control, 0),
        lines_until: place(offset_of!(Waits, lines_until)),
        count: Place::new(Anchor::Count, 0),
        spin: place(offset_of!(Waits, spin)),
        stream: place(offset_of!(Waits, stream)),
    };
    let exec = ExecPage::new(&event_wait_thunk(PC, places).code);
    let event = Box::new(AtomicU8::new(0));
    let mut waits = Box::new(Waits::default());
    waits.events = Cell {
        readable: 1,
        value: &*event as *const AtomicU8 as u64,
    };
    waits.waits.readable = 1;
    waits.lines_until = 101;
    let mut control = Box::new(ChainControl::default());
    let published = Box::new(CountState::default());
    published.offset.store(100, Relaxed);
    published.ceiling.store(u64::MAX, Relaxed);
    let mut count = Box::new(Count {
        state: &*published as *const CountState as u64,
        ..Count::default()
    });
    let mut state = GuestState::default();
    state.anchors[Anchor::Mirrors] = &mut *waits as *mut Waits as u64;
    state.anchors[Anchor::Control] = &mut *control as *mut ChainControl as u64;
    state.anchors[Anchor::Count] = &mut *count as *mut Count as u64;

    let next = Exit {
        pc: PC.0 + 4,
        kind: ExitKind::Fallthrough as u64,
    };
    let miss = Exit {
        pc: PC.0,
        kind: ExitKind::System as u64,
    };

    // Engine-held monitor always exits immediately even if exclusive_bytes != 0.
    waits.monitor = 1;
    state.exclusive_bytes = 8;
    assert_eq!(exec.run(&mut state), miss);
    assert_eq!(waits.spin.held, 1);
    assert_eq!(waits.spin.held_completed, 0);

    // Clear engine monitor; native monitor-spin completes up to 16 times, then exits.
    waits.monitor = 0;
    for step in 0..16 {
        assert_eq!(exec.run(&mut state), next, "step {step}");
        assert_eq!(state.exclusive_bytes, 8);
    }
    assert_eq!(waits.spin.held_streak, 16);
    assert_eq!(waits.spin.held_completed, 16);
    assert_eq!(waits.spin.held, 1);
    assert_eq!(exec.run(&mut state), miss);
    assert_eq!(waits.spin.held, 2);

    // If a deadline is due (count >= lines_until), exits before spinning.
    waits.spin = EventSpin::default();
    waits.lines_until = 100;
    assert_eq!(exec.run(&mut state), miss);
    assert_eq!(waits.spin, EventSpin::default());
}

#[test]
fn opt3_key_write_thunk_only_clears_target_key_and_marks_dirty() {
    #[repr(C)]
    struct PtrArea {
        tags: [u64; TAG_WORDS],
        dirty: u64,
    }
    const PC: GuestAddress = GuestAddress(0x5000);
    let mut storage = Box::new(0x1111_2222_3333_4444_u64);
    let cell = Box::new(Cell {
        readable: 1,
        value: &mut *storage as *mut u64 as u64,
    });
    let mut ptr = Box::new(PtrArea {
        tags: [0x11, 0x22, 0x33, 0x44, 0x55],
        dirty: 0,
    });
    let tag = Place::new(Anchor::Pointer, offset_of!(PtrArea, tags) + 8);
    let dirty = Place::new(Anchor::Pointer, offset_of!(PtrArea, dirty));
    let exec = ExecPage::new(
        &key_write_thunk(PC, 3, Place::new(Anchor::Mirrors, 0), tag, dirty, 1).code,
    );

    let mut state = GuestState::default();
    state.anchors[Anchor::Mirrors] = &*cell as *const Cell as u64;
    state.anchors[Anchor::Pointer] = &mut *ptr as *mut PtrArea as u64;

    // Unchanged value keeps all tags and dirty == 0.
    state.x[3] = 0x1111_2222_3333_4444;
    assert_eq!(
        exec.run(&mut state),
        Exit {
            pc: PC.0 + 4,
            kind: ExitKind::Fallthrough as u64,
        }
    );
    assert_eq!(ptr.tags, [0x11, 0x22, 0x33, 0x44, 0x55]);
    assert_eq!(ptr.dirty, 0);

    // Changed value zeroes ONLY tags[1] and sets bit 1 in dirty.
    state.x[3] = 0xaaaa_bbbb_cccc_dddd;
    assert_eq!(
        exec.run(&mut state),
        Exit {
            pc: PC.0 + 4,
            kind: ExitKind::Fallthrough as u64,
        }
    );
    assert_eq!(*storage, 0xaaaa_bbbb_cccc_dddd);
    assert_eq!(ptr.tags, [0x11, 0, 0x33, 0x44, 0x55]);
    assert_eq!(ptr.dirty, 1 << 1);
}

#[test]
fn opt4_differential_10000_canonical_and_noncanonical_pointers() {
    if !std::arch::is_x86_feature_detected!("aes") {
        return;
    }

    const PI_CONSTANTS: [u64; 12] = [
        0x1319_8a2e_0370_7344,
        0xa409_3822_299f_31d0,
        0x082e_fa98_ec4e_6c89,
        0x4528_21e6_38d0_1377,
        0xbe54_66cf_34e9_0c6c,
        0xc0ac_29b7_c97c_50dd,
        0x3f84_d5b5_b547_0917,
        0x9216_d5d9_8979_fb1b,
        0xd131_0ba6_98df_b5ac,
        0x2ffd_72db_d01a_dfb7,
        0xb8e1_afed_6a26_7e96,
        0xba7c_9045_f12c_7f99,
    ];
    fn aes_schedule(key: [u64; 2]) -> [[u64; 2]; 7] {
        let mut s = [key; 7];
        for (r, w) in s[1..].iter_mut().enumerate() {
            w[0] ^= PI_CONSTANTS[2 * r];
            w[1] ^= PI_CONSTANTS[2 * r + 1];
        }
        s
    }
    fn tcr_range(tcr: u64, data: bool, upper: bool, classic: bool) -> Range {
        let ignores = |u: bool| {
            let (tbi, tbid) = if u { (38, 52) } else { (37, 51) };
            tcr & (1 << tbi) != 0 && !(!data && tcr & (1 << tbid) != 0)
        };
        let tbi = ignores(upper);
        let tnsz = ((if upper { tcr >> 16 } else { tcr }) & 63).clamp(16, 39);
        let addr_bits = 64 - tnsz as u32;
        let top_shift = if tbi { 55 } else { 63 };
        let below_top = if top_shift == 63 {
            u64::MAX
        } else {
            (1u64 << (top_shift + 1)) - 1
        };
        let ext = below_top & !((1u64 << addr_bits) - 1);
        let select_bit63 = !ignores(false) && !ignores(true);
        Range::new(ext, upper, classic, select_bit63)
    }

    #[repr(C)]
    struct PointerBlock {
        tags: [u64; TAG_WORDS],
        cipher: Cipher,
        ctx_ptr: u64,
        version_idx: u64,
        tcr: u64,
    }

    struct CtxEntry {
        ctx: Context,
    }

    extern "sysv64" fn fallback_service(
        pointer_anchor: u64,
        request: u32,
        pointer: u64,
        modifier: u64,
    ) -> Completion {
        let block = unsafe { &*(pointer_anchor as *const PointerBlock) };
        let contexts = unsafe { &*(block.ctx_ptr as *const [CtxEntry; 24]) };
        let ctx = &contexts[block.version_idx as usize].ctx;
        let (k, auth, combined) = pointer::requested(request);
        let pauth_key = match k {
            PointerAuthenticationKey::Ia => Key::Ia,
            PointerAuthenticationKey::Ib => Key::Ib,
            PointerAuthenticationKey::Da => Key::Da,
            PointerAuthenticationKey::Db => Key::Db,
        };
        if !auth {
            let value = ctx.sign(pauth_key, pointer, modifier).unwrap();
            Completion {
                completed: 1,
                value,
            }
        } else {
            match ctx.authenticate_operation(pauth_key, pointer, modifier, combined) {
                Ok(r) if r.authenticated => Completion {
                    completed: 1,
                    value: r.pointer,
                },
                _ => Completion::default(),
            }
        }
    }

    const PC: GuestAddress = GuestAddress(0x6000);
    const KEY_WORDS: [[u64; 2]; 5] = [
        [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00],
        [0x2233_4455_6677_8899, 0xaabb_ccdd_eeff_0011],
        [0x3344_5566_7788_99aa, 0xbbcc_ddee_ff00_1122],
        [0x4455_6677_8899_aabb, 0xccdd_eeff_0011_2233],
        [0x5566_7788_99aa_bbcc, 0xddee_ff00_1122_3344],
    ];
    const VERSIONS: [Version; 4] = [
        Version::Classic,
        Version::Enhanced,
        Version::Faulting,
        Version::FaultingCombined,
    ];
    const TCRS: [u64; 6] = [
        25 | 25 << 16 | 1 << 37,
        17 | 25 << 16 | 1 << 37 | 1 << 51,
        17 | 17 << 16 | 1 << 37 | 1 << 38,
        25 | 25 << 16,
        16 | 39 << 16 | 1 << 38 | 1 << 52,
        39 | 16 << 16 | 1 << 38,
    ];
    let keys = [
        PointerAuthenticationKey::Ia,
        PointerAuthenticationKey::Ib,
        PointerAuthenticationKey::Da,
        PointerAuthenticationKey::Db,
    ];
    let key_map = [Key::Ia, Key::Ib, Key::Da, Key::Db];

    let contexts: Vec<CtxEntry> = VERSIONS
        .iter()
        .flat_map(|&v| {
            TCRS.iter().map(move |&tcr| CtxEntry {
                ctx: Context::new_with_version(
                    0,
                    Keys::from_words(KEY_WORDS[0], KEY_WORDS[1], KEY_WORDS[2], KEY_WORDS[3])
                        .with_generic_words(KEY_WORDS[4]),
                    v,
                )
                .with_translation_regime(tcr)
                .with_implementation_defined_cipher(),
            })
        })
        .collect();

    let tags_place = Place::new(Anchor::Pointer, offset_of!(PointerBlock, tags));
    let cipher_place = Place::new(Anchor::Pointer, offset_of!(PointerBlock, cipher));
    let execs: Vec<ExecPage> = keys
        .iter()
        .map(|&key| {
            let op = Operation::Sign {
                key,
                destination: 3,
                modifier: stela_compiler::block::PointerAuthenticationModifier::Register(5),
            };
            let form = Form::of(op).unwrap();
            ExecPage::new(
                &pointer::thunk(
                    form,
                    PC,
                    tags_place,
                    fallback_service as *const () as usize as u64,
                    Some(cipher_place),
                )
                .code,
            )
        })
        .collect();

    let mut block = Box::new(PointerBlock {
        tags: [
            pointer::tag(1, 0, 0),
            pointer::tag(1, 1, 0),
            pointer::tag(1, 2, 0),
            pointer::tag(1, 3, 0),
            pointer::tag(1, GENERIC_KEY, 0),
        ],
        cipher: Cipher {
            schedules: core::array::from_fn(|i| aes_schedule(KEY_WORDS[i])),
            ranges: [[Range::default(); 2]; 2],
        },
        ctx_ptr: contexts.as_ptr() as u64,
        version_idx: 0,
        tcr: 0,
    });

    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    const SAMPLES: usize = 10_000;
    for sample in 0..SAMPLES {
        let combo = sample % contexts.len();
        let v_idx = combo / TCRS.len();
        let t_idx = combo % TCRS.len();
        let version = VERSIONS[v_idx];
        let tcr = TCRS[t_idx];
        let classic = version == Version::Classic;
        block.version_idx = combo as u64;
        block.tcr = tcr;
        block.cipher.ranges = [false, true].map(|data| {
            [false, true].map(|upper| tcr_range(tcr, data, upper, classic))
        });

        let k_idx = (sample / contexts.len()) % keys.len();
        let raw = next_u64();
        let pointer = match sample % 4 {
            0 => raw & 0x0000_7fff_ffff_ffff,
            1 => raw | 0xffff_ff80_0000_0000,
            2 => (raw & !(1u64 << 55)) | ((sample as u64 & 4) << 53),
            _ => raw,
        };
        let modifier = next_u64();

        let mut state = GuestState::default();
        state.anchors[Anchor::Pointer] = &mut *block as *mut PointerBlock as u64;
        state.x[3] = pointer;
        state.x[5] = modifier;
        assert_eq!(
            execs[k_idx].run(&mut state),
            Exit {
                pc: PC.0 + 4,
                kind: ExitKind::Fallthrough as u64,
            }
        );
        let expected = contexts[combo].ctx.sign(key_map[k_idx], pointer, modifier).unwrap();
        assert_eq!(
            state.x[3], expected,
            "sample={sample} version={version:?} tcr={tcr:#x} key={:?} ptr={pointer:#x}",
            keys[k_idx]
        );
    }
}

#[test]
fn opt5_table_switch_finds_all_32_entry_slots() {
    assert_eq!(ENTRIES, 32);
    #[repr(C)]
    struct World {
        cell: Cell,
        register: u64,
        table: Table,
        contexts: [u64; 2],
        moves: u64,
        salts: [u32; 2],
        contexts_generation: u64,
        translating: u32,
        pending: u8,
    }
    const PC: GuestAddress = GuestAddress(0x7000);
    const RT: u8 = 3;
    const UPPER: u64 = 0x77;
    let at = |offset: usize| Place::new(Anchor::Mirrors, offset);
    let places = SwitchPlaces {
        table: at(offset_of!(World, table)),
        contexts: at(offset_of!(World, contexts)),
        moves: at(offset_of!(World, moves)),
        salts: at(offset_of!(World, salts)),
        contexts_generation: at(offset_of!(World, contexts_generation)),
        closes: vec![],
        cr3: None,
        isolate: false,
    };
    let all = Written {
        keep: u64::MAX,
        set: 0,
    };
    let exec = ExecPage::new(&switch_thunk(PC, RT, at(offset_of!(World, cell)), all, &places).code);

    for slot in 0..ENTRIES as u64 {
        let mut world = Box::new(World {
            cell: Cell::default(),
            register: 0x1000,
            table: Table::default(),
            contexts: [0x11, UPPER],
            moves: 0,
            salts: [0x21, 0x22],
            contexts_generation: 9,
            translating: 0x100,
            pending: 0,
        });
        world.cell = Cell {
            readable: 1,
            value: &world.register as *const u64 as u64,
        };
        world.table.translating = &world.translating as *const u32 as u64;
        world.table.pending = &world.pending as *const u8 as u64;
        for other in 0..slot {
            world.table.keep(Entry {
                value: 0x9000 + other,
                upper: UPPER,
                ..Entry::default()
            });
        }
        world.table.keep(Entry {
            value: 0xa000,
            upper: UPPER,
            lower: 0x99 + slot,
            salt: 0x55,
            translating: 0x200,
            ..Entry::default()
        });
        let mut state = GuestState::default();
        state.x[RT as usize] = 0xa000;
        state.anchors[Anchor::Mirrors] = &mut *world as *mut World as u64;
        assert_eq!(
            exec.run(&mut state),
            Exit {
                pc: PC.0 + 4,
                kind: ExitKind::Fallthrough as u64,
            },
            "slot {slot}"
        );
        assert_eq!(world.contexts[0], 0x99 + slot, "slot {slot}");
        assert_eq!(world.moves, 1, "slot {slot}");
    }
    let _ = (Sets::default(), table_switch::ENTRIES);
}
