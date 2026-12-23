# Differences from Stambha 0.6.1 (Haswell / lavapipe port)

Concise English summary of the changes in the `haswell-port` worktree relative to the
Stambha 0.6.1 EFI originally shipped on the USB stick (base commit `15e62270a`).
The full chronological record is in `CHANGES_SINCE_STAMBHA_0.6.1.md`.

**Scope:** 63 files, +1590 / -279 lines (all uncommitted).
**Target:** Toshiba laptop, Core i5-4200U, Intel HD 4400 (Haswell, Gen7.5, `8086:0a16`), 8.5 GB, 1366x768.
**Goal:** boot macOS without an NVIDIA GPU — i915 drives the panel and lavapipe (llvmpipe) provides the Metal device in software.
The stock EFI stopped at `no driver here runs Stambha's Metal device on this Intel GPU` / `STELA FATAL macOS cannot run without a GPU`.

## 1. Haswell enablement for i915
- Add the 60 Haswell device IDs to `i915.rs`, `names/coverage.rs`, `stack.rs`, and the DMC firmware recipes (DMC made optional).
- Gen6-style stolen-memory early quirk (GMS bits 7:3, 32 MiB granularity, 32-bit BSM) in `intel_stolen.rs`.
- Empty-inventory case still builds a firmware target (`fallback: I915_TARGET`) and binds VBT.
- `selection.rs::driven()` now treats a software stack as a drawing GPU; previously i915's `draws() == false` prevented any GPU from starting.

## 2. Software (lavapipe) Metal stack
- Sparse checkouts extended for LLVM `CodeGen`/`ExecutionEngine`/`RuntimeDyld`/`Target/X86` and Mesa `lavapipe`.
- `xtask/src/gpu/llvm.rs`: 12 → 45 LLVM libraries, two-stage `llvm-min-tblgen` bootstrap
  (full tblgen needs generated headers), JIT memory (`jit_memory.cpp`) and ~27 missing stub
  symbols in `namespace llvm`, plus duplicate-symbol removals and a `manipulators.h` workaround.
- `xtask/src/gpu/nvk.rs`: `STELA_VULKAN_SWRAST=1` builds `libvulkan_lvp.so` with
  `-Dllvm=enabled -Dgallium-drivers=llvmpipe -Dcpp_rtti=true`; idempotent driver list avoids
  retriggering all 2208 Linux C units on every build.
- New `DriverId::MesaLlvmPipe = 13` and `metal/software.rs`; software devices are selected by
  driver id rather than PCI identity (`NativeBackend::serves`).
- New Mesa stand-ins (`lvp_nir_options.c`, `lp_disassemble.c`) and `linux/udmabuf.h` for
  `VK_EXT_external_memory_dma_buf`.

## 3. Boot and kernel-side fixes
- ACPICA continuation: ACPI hardware mode disabled on this machine; laptop features marked
  `Skipped`, lid notify suppressed, synthetic thread id when hardware is inactive.
- Three subtract-overflow panics fixed in `stela-compiler/src/x86_64/block.rs` and `engine/gpu/gate.rs`.
- New Linux patch `0234-a-haswell-panel-left-on.patch`: skip PPS `PP_READY` waits when the panel
  was left on (keep eDP registered — dropping it caused `dotclock = 0`), plus `0235-debug-i915-init.patch`
  early-return in `__engines_record_defaults`.
- SEP credentials: environment slots 69/75 keep their `PROVIDER` hook (the data
  provider), so an unstored read is still refused as unmodeled; the temporary
  plain-data behavior is not used.
- New boot flags `--no-guest-hid` and `--no-guest-gpu-kext` (current config uses the former) to
  avoid IOUSBHostInterface busy matching and an IORegistry root busy chain.

## 4. Guest Metal plugin (`guest/stela-gpu/`)
- `supportsFamily:` answers Apple8/9 and the negative "Common" families from the Apple7
  capability table (macOS 27 QuartzCore/MPSCore ask for them); Apple10 stays NO until its
  sampler features are modeled.
- `newBufferWithBytesNoCopy:` returns `nil` when the guest's pages cannot be wired:
  it reports the failure instead of falling back to a private allocation plus copy,
  which would break sharing (later caller writes and GPU writes would miss it).
- IORegistry dump instrumentation in the kext; `OSBundleRequired = Root` in `Info.plist`.
- UART console text is mirrored onto the GOP framebuffer and reclaimed after GPU retirement.

## 5. Vulkan dma-buf import (current work)
- `native.rs::allocate_import` retries `vkAllocateMemory` without `MEMORY_ALLOCATE_DEVICE_ADDRESS`
  when lavapipe rejects the import.
- `crates/stela-linux/src/compat/kernel/exported.c`: the exported dma-buf had no `.mmap`, so
  lavapipe's `mmap(fd, ...)` returned `EINVAL` → `VK_ERROR_INVALID_EXTERNAL_HANDLE` →
  guest `0xe00002bd` (`kIOReturnNoMemory`). Added `.mmap = mmap_exported`, which installs a
  `vm_ops->fault` handler that inserts the runs' guest physical pages with
  `vmf_insert_pfn_prot` (the i915 `remap_io_sg` pattern). The first attempt used
  `apply_to_page_range` at mmap time, which fails because it requires a fault in progress.

## 6. Status
- The macOS installer completes and the guest boots; WindowServer opens the accelerator and
  reaches `GPU CALLS`, but `GPU COMPILER compiled=0` persists and WindowServer restarts.
- Verified: StelaGPU bundle/kext load, gate opens (`GUEST SESSION ... open=1` seen earlier),
  SEP ACM loop fixed, UART→framebuffer mirroring works, boot log is a 16 MiB ring.
- Still unsupported (non-fatal): Wi-Fi `8086:08b1`, HD Audio.
- Build: Rust 1.99.1, `/usr/bin/clang-22`, `STELA_VULKAN_SWRAST=1`,
  `BISON_PKGDATADIR`/`M4` from `/tmp/opencode/tools-root`. Every command below needs the full
  split series merged (#129 patch series, #130 driver+boot, #131 this PR): a split branch alone
  has no software Metal device (lavapipe's driver ID is excluded and physical-device selection
  still requires a PCI identity). The GPU archives must also be built first (`cargo xtask boot
  build`, which fetches first, or `cargo xtask gpu fetch` then `cargo xtask gpu nvk`): on a clean
  tree `stela-mesa`'s `build.rs` requires them.
  Release EFI is then built with
  `cargo build --locked --manifest-path crates/stela-boot/Cargo.toml --target x86_64-unknown-uefi
  --target-dir target/boot --release --features nvk,amdgpu,intel`, stripped with `llvm-objcopy`,
  then copied to the ESP as `EFI/BOOT/BOOTX64.EFI`.
