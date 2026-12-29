use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::io::{self, Write};
use stela_compiler::{GuestAddress, GuestState, TargetCpu, block::BlockProfile};
use stela_engine::blocks::{BlockRuntime, StopReason, ThreadState};

mod qemu;

const RUNTIME_KIND: &str = "stambha-hosted";
const RUNTIME_API: &str = "0.1.0";

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Report the runtime protocol and available capabilities as JSON.
    Info,
    /// Translate and execute the built-in ARM64 program.
    SelfTest,
    /// Prepare a launch command for the Stambha UEFI engine under QEMU.
    BootPlan(Box<qemu::BootOptions>),
}

#[derive(Serialize)]
struct RuntimeInfo {
    runtime_kind: &'static str,
    runtime_api: &'static str,
    engine_version: &'static str,
    host_os: &'static str,
    host_arch: &'static str,
    capabilities: Capabilities,
}

#[derive(Serialize)]
struct Capabilities {
    native_arm64_self_test: bool,
    qemu_uefi_boot_plan: bool,
    macos_boot: bool,
}

#[derive(Serialize)]
struct SelfTestReport {
    runtime_api: &'static str,
    guest_arch: &'static str,
    blocks_executed: usize,
    blocks_compiled: usize,
    result: u64,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Info => write_json(&RuntimeInfo {
            runtime_kind: RUNTIME_KIND,
            runtime_api: RUNTIME_API,
            engine_version: env!("CARGO_PKG_VERSION"),
            host_os: std::env::consts::OS,
            host_arch: std::env::consts::ARCH,
            capabilities: Capabilities {
                native_arm64_self_test: stela_engine::execution::platform::ensure_supported()
                    .is_ok(),
                qemu_uefi_boot_plan: true,
                macos_boot: false,
            },
        }),
        Command::SelfTest => write_json(&self_test()?),
        Command::BootPlan(options) => write_json(&options.prepare()?),
    }
}

fn write_json(value: &impl Serialize) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}

fn self_test() -> Result<SelfTestReport> {
    stela_engine::execution::platform::ensure_supported()?;
    const ENTRY: GuestAddress = GuestAddress(0x1000);
    const RETURN: GuestAddress = GuestAddress(0x2000);
    const PROGRAM: [u32; 5] = [
        0xd2800500, // MOV X0, #40
        0x14000002, // B past the next instruction
        0xd2800c60, // MOV X0, #99 (skipped)
        0x91000800, // ADD X0, X0, #2
        0xd65f03c0, // RET
    ];
    let cache = tempfile::tempdir().context("create temporary self-test cache")?;
    let mut engine = BlockRuntime::new_for_target(
        1,
        cache.path().to_path_buf(),
        BlockProfile::ORDINARY,
        TargetCpu::Baseline,
    );
    engine.register_code(
        ENTRY,
        PROGRAM.into_iter().flat_map(u32::to_le_bytes).collect(),
    )?;
    let mut thread = ThreadState {
        pc: ENTRY,
        registers: GuestState::default(),
    };
    thread.registers.x[30] = RETURN.0;

    // SAFETY: the built-in instructions have no memory accesses and the only
    // dynamic branch goes to the explicit stop address.
    let outcome = unsafe { engine.run(&mut thread, Some(RETURN), 8)? };
    ensure!(
        outcome.reason == StopReason::StopAddress && thread.pc == RETURN,
        "ARM64 self-test stopped at {:#x} with {:?}",
        thread.pc.0,
        outcome.reason
    );
    ensure!(
        thread.registers.x[0] == 42 && outcome.blocks_executed == 2 && outcome.compiled_blocks == 2,
        "unexpected ARM64 translation result or block counts"
    );
    Ok(SelfTestReport {
        runtime_api: RUNTIME_API,
        guest_arch: "arm64",
        blocks_executed: outcome.blocks_executed,
        blocks_compiled: outcome.compiled_blocks,
        result: thread.registers.x[0],
    })
}
