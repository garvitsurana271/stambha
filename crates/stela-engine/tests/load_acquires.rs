//! LDAR, LDAPR and LDAPUR read what the architecture says at every offset of
//! a 16-byte granule, and fault where it says: natively, against the bytes
//! in memory. A naturally aligned access, one inside its quadword, one that
//! crosses it and one that crosses the granule each take their own path.
#![cfg(all(
    feature = "test-support",
    feature = "std",
    target_arch = "x86_64",
    target_os = "linux"
))]
use anyhow::Result;
use stela_compiler::{GuestState, TargetCpu};
use stela_engine::machine::{Stop, system::Register};
#[path = "support/store_host.rs"]
#[allow(dead_code, reason = "these tests use only part of the host")]
mod store_host;
use store_host::{Mapping, machine};

const HOST_PAGE: u64 = 4096;
const MAPPING_BYTES: usize = 4 * HOST_PAGE as usize;
const GRANULE: u64 = 16;
const SCTLR_NAA: u64 = 1 << 6;
/// EC 0x24 (a Data Abort from EL0) with IL and DFSC 0b100001 (Alignment).
const ALIGNMENT_FAULT: u64 = 0x9200_0021;
const DATA: usize = 3;
const PREFIX: u32 = 0x9100_04a5; // add x5,x5,#1
const SUFFIX: u32 = 0x9100_04c6; // add x6,x6,#1

struct Load {
    name: &'static str,
    word: u32,
    bytes: usize,
    /// Sign-extended to this many bits, or zero-extended.
    signed: Option<u32>,
    /// The displacement the word encodes.
    displacement: i64,
}

/// Every load-acquire of 2, 4 and 8 bytes into X3 from X0.
fn loads() -> Vec<Load> {
    let load = |name, word, bytes, signed, displacement| Load {
        name,
        word: word | DATA as u32,
        bytes,
        signed,
        displacement,
    };
    vec![
        load("ldarh w", 0x48df_fc00, 2, None, 0),
        load("ldar w", 0x88df_fc00, 4, None, 0),
        load("ldar x", 0xc8df_fc00, 8, None, 0),
        load("ldaprh w", 0x78bf_c000, 2, None, 0),
        load("ldapr w", 0xb8bf_c000, 4, None, 0),
        load("ldapr x", 0xf8bf_c000, 8, None, 0),
        load("ldapurh w,#5", 0x5940_5000, 2, None, 5),
        load("ldapur w,#5", 0x9940_5000, 4, None, 5),
        load("ldapur x,#5", 0xd940_5000, 8, None, 5),
        load("ldapur x,#-8", 0xd95f_8000, 8, None, -8),
        load("ldapursh w", 0x59c0_0000, 2, Some(32), 0),
        load("ldapursh x", 0x5980_0000, 2, Some(64), 0),
        load("ldapursw x", 0x9980_0000, 4, Some(64), 0),
    ]
}

/// Bytes that all differ inside a granule, some with their top bit set.
fn contents() -> Vec<u8> {
    (0..MAPPING_BYTES)
        .map(|at| (at as u8).wrapping_mul(0x3b) ^ 0x95)
        .collect()
}

fn value(memory: &[u8], at: usize, load: &Load) -> u64 {
    let mut raw = [0; 8];
    raw[..load.bytes].copy_from_slice(&memory[at..at + load.bytes]);
    let raw = u64::from_le_bytes(raw);
    let unused = 64 - 8 * load.bytes as u32;
    match load.signed {
        None => raw,
        Some(width) => {
            let wide = ((raw << unused) as i64 >> unused) as u64;
            if width == 32 {
                wide & 0xffff_ffff
            } else {
                wide
            }
        }
    }
}

fn initial() -> GuestState {
    GuestState {
        x: std::array::from_fn(|index| 0x9234_5678_9abc_def0_u64.rotate_left(index as u32)),
        v: std::array::from_fn(|index| [index as u64 ^ 0xfedc_ba98, !(index as u64)]),
        nzcv: 0xa000_0000,
        ..GuestState::default()
    }
}

/// This host, and this host taking Intel's path, which one thread cannot
/// tell from its own.
fn targets() -> [TargetCpu; 2] {
    [TargetCpu::detect(), TargetCpu::detect().with_line_atomic()]
}

#[test]
fn load_acquires_read_memory_or_fault_at_every_offset_of_a_granule() -> Result<()> {
    let data = Mapping::new()?;
    let code = Mapping::new()?;
    let memory = contents();
    assert!(data.write(data.0, &memory));
    for target in targets() {
        for naa in [false, true] {
            for load in loads() {
                for sp in [false, true] {
                    // An SP base is ordinary with its alignment check off.
                    let word = load.word | if sp { 31 << 5 } else { 0 };
                    let words = [PREFIX, word, SUFFIX];
                    let mut machine = machine(&code, &data, &words, target)?;
                    if naa {
                        let sctlr = machine.cpu.read(Register::SCTLR_EL1);
                        machine
                            .cpu
                            .registers
                            .set_raw(Register::SCTLR_EL1, 0, sctlr | SCTLR_NAA);
                    }
                    for offset in 0..2 * GRANULE {
                        let context = format!("{} sp={sp} naa={naa} offset {offset}", load.name);
                        let address = data.0 + HOST_PAGE - GRANULE + offset;
                        let mut expected = initial();
                        let base = address.wrapping_add_signed(-load.displacement);
                        if sp {
                            expected.sp = base;
                        } else {
                            expected.x[0] = base;
                        }
                        machine.cpu.state = expected.clone();
                        machine.cpu.pc = code.0;
                        let stop = machine.run(machine.statistics.blocks + 64);
                        expected.x[5] += 1;
                        let crosses = offset % GRANULE + load.bytes as u64 > GRANULE;
                        if crosses && !naa {
                            let vector = machine.host.lower_synchronous();
                            assert_eq!(stop, Stop::Breakpoint(vector), "{context}");
                            let read = |register| machine.cpu.read(register);
                            assert_eq!(read(Register::ESR_EL1), ALIGNMENT_FAULT, "{context}");
                            assert_eq!(read(Register::FAR_EL1), address, "{context}");
                            assert_eq!(read(Register::ELR_EL1), code.0 + 4, "{context}");
                            // The handler runs on EL1's own stack pointer.
                            assert_eq!(read(Register::SP_EL0), expected.sp, "{context}");
                            expected.sp = machine.cpu.state.sp;
                            assert_eq!(machine.cpu.state, expected, "{context}");
                            machine.resume_exception().unwrap();
                        } else {
                            assert_eq!(stop, Stop::Breakpoint(code.0 + 12), "{context}");
                            let at = (address - data.0) as usize;
                            expected.x[DATA] = value(&memory, at, &load);
                            expected.x[6] += 1;
                            assert_eq!(machine.cpu.state, expected, "{context}");
                        }
                    }
                }
            }
        }
    }
    assert_eq!(data.read(data.0, MAPPING_BYTES).unwrap(), memory);
    Ok(())
}

#[test]
fn a_load_acquire_of_an_unreadable_page_faults_at_its_own_instruction() -> Result<()> {
    let data = Mapping::new()?;
    let code = Mapping::new()?;
    let memory = contents();
    assert!(data.write(data.0, &memory));
    for load in loads() {
        let words = [PREFIX, load.word, SUFFIX];
        let mut machine = machine(&code, &data, &words, TargetCpu::detect())?;
        // Aligned, and at every offset that stays in the granule.
        for offset in 0..=GRANULE - load.bytes as u64 {
            let context = format!("{} offset {offset}", load.name);
            let address = data.0 + HOST_PAGE + offset;
            let mut expected = initial();
            expected.x[0] = address.wrapping_add_signed(-load.displacement);
            machine.cpu.state = expected.clone();
            machine.cpu.pc = code.0;
            data.protect(HOST_PAGE as usize, HOST_PAGE as usize, false)?;
            let stop = machine.run(machine.statistics.blocks + 64);
            data.protect(HOST_PAGE as usize, HOST_PAGE as usize, true)?;
            let vector = machine.host.lower_synchronous();
            assert_eq!(stop, Stop::Breakpoint(vector), "{context}");
            assert_eq!(machine.cpu.read(Register::ELR_EL1), code.0 + 4, "{context}");
            // The host names the first byte it could not read, and a load
            // that crosses its quadword reads the whole granule.
            let snapshot = offset % 8 + load.bytes as u64 > 8;
            let named = if snapshot { address - offset } else { address };
            assert_eq!(machine.cpu.read(Register::FAR_EL1), named, "{context}");
            expected.x[5] += 1;
            assert_eq!(machine.cpu.state, expected, "{context}");
            machine.resume_exception().unwrap();
            let end = machine.run(machine.statistics.blocks + 64);
            assert_eq!(end, Stop::Breakpoint(code.0 + 12), "{context}");
            expected.x[DATA] = value(&memory, (address - data.0) as usize, &load);
            expected.x[6] += 1;
            assert_eq!(machine.cpu.state, expected, "{context}");
        }
    }
    Ok(())
}
