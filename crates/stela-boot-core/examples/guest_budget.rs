//! Estimate QEMU MiB for a measured hosted boot with no integrated GPU.
//! Inputs are the executor count, observed pre-plan overhead, reclaimed
//! memory after firmware exit and desired guest size, all sizes in MiB.
use stela_boot_core::host_memory::{GpuMemory, sizes};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut next = || {
        args.next()
            .expect("expected cores overhead reclaimed target")
            .parse::<u32>()
            .expect("expected an unsigned integer")
    };
    let cores = next() as usize;
    let (overhead, reclaimed, target) = (next(), next(), next());
    assert!((1..=64).contains(&cores) && reclaimed <= overhead && overhead <= 65536);
    for mib in overhead + 4096..=65536 {
        let free = u64::from(mib - overhead) << 20;
        if let Ok(plan) = sizes(free, cores, cores, GpuMemory::Own) {
            let guest = (plan.guest >> 20) + u64::from(reclaimed);
            if guest >= u64::from(target) {
                println!(
                    "QEMU={mib} guest={guest} heap={} code={} tables={} MiB",
                    plan.heap >> 20,
                    plan.code.bytes >> 20,
                    plan.pool >> 20
                );
                return;
            }
        }
    }
    panic!("no matching configuration up to 64 GiB");
}
