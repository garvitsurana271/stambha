# Stambha Haswell Port — Current Status

Branch `haswell-wip`, HEAD `9c248ea00`, build version **0.6.5**. This file
describes the tree as of 2026-12-09: the stable magenta baseline. The
boot-by-boot record from the bring-up is kept in §8.

## 1. Goal

Bring macOS up to a GUI on Stambha on real hardware: a Toshiba i5-4200U with
Intel HD Graphics 4400 (Gen7.5 Haswell, `8086:0a16`), and reach a visible
display. Metal runs through Stambha's Metal-to-Vulkan layer (hasvk); display
output must reach the firmware framebuffer and must not depend on GPU
composition.

## 2. Where it stands

- The macOS guest boots and reaches **WindowServer / MenuBarAgent / Language
  Chooser** (about 290–300 s warm, about 950 s cold).
- The display path is proven end to end **when a diagnostic fallback fills
  every fragment shader with magenta**: the working image of IOSurface
  `surface=11`, texture `10` (`R32G32B32A32Sfloat`, 1366x768, layer 0) is read
  back by the GPU on the read-back queue and presented through `GopScanout`.
  The first full magenta screen appears at ~367 s.
- Boot 198 (the stable build) ran 26 minutes with WindowServer, MenuBarAgent,
  Language Chooser and VTDecoderXPCService alive: no panic, no CPU watchdog,
  backlight on.
- Boot 212 (config `d10384db`) dropped the magenta fallback and compiled the
  guest's own shaders. The out-of-memory refusal is gone and WindowServer
  survives (`crashes=0`, no CPU or userspace watchdog), but the screen is
  still black: `fixed_frag_lph_cpf` now compiles (one specialization takes
  343 s of slices), and the real shaders' formatless storage-image reads are
  rejected by hasvk (`format 0`), so their draws are dropped (§4).
- Boot 213 (config `a98ab6c5`) names the 32-bit storage format, and the
  format-0 refusal disappears. The guest now renders and presents:
  `presented_60s=73`, 142 timed `fixed_frag_lph_cpf` draws, a 64-frame
  10-second burst at ~770 s, and WindowServer/MenuBarAgent/Language Chooser
  all up. The host read-back still sees `nonblack=0` because the
  CoreAnimation tiles are BGRA8 read-write storage images, which Haswell
  cannot read (`format 44`).
- Boot 214 (config `ab549a74`) routes read-write texture reads through the
  sampled view, but the `format 44` refusals remained: `nir_opt_access` marks
  images write-only from a shader-wide flag unless the variable is
  `restrict`, so the storage images were still treated as read and hasvk
  kept the null lowered surface; the tile writes were dropped. The guest
  rendered 403 timed draws and 57 presents, but the display working image
  stayed zero and the user powered off at 771 s.
- The `969f550f` build marks the image heap variables `ACCESS_RESTRICT` so
  `nir_opt_access` decides access per binding; a storage image no use loads
  is then write-only and takes hasvk's raw storage surface.
- Boot 215 (config `969f550f`) still refused the `format 44` images: the
  reads that remain are the imageblock/tile paths (`tile_load`, `load_plane`,
  `tile_store`), which genuinely read the BGRA8 attachment storage. The
  compile finished at 640 s; at 700.670 s the guest panicked with
  `WDT timeout: CPU 3 failed to respond`, `wdog: panic chipreset` turned the
  backlight off, and the user saw a blackout at ~640 s. The
  `de370faa` build stops advertising Metal imageblocks/tile functions, so
  CoreAnimation should take a non-tile path that needs no BGRA8 storage
  read (and may not compile the 400 s Vfx shader at all).
- Boot 217 (config `157df4f5`) made the tile/framebuffer-fetch reads go
  through sampled views; the `format 44` refusals disappeared and the
  `fixed_frag` shader stayed at 22/112 regs, but at 226.985 s Stela itself
  stopped with `STAMBHA FATAL unexpected x86 exception in the system engine:
  vector=14 error=0x2 ... cr2=0x8` at `image+0x21d169f` (a null BTreeMap
  node write, near `alloc::collections::btree::node::...do_merge`). The
  `STAMBHA STOPPED code=0x11` path then turned the backlight off. The
  sampled-attachment change is reverted and the USB is back on the stable
  magenta baseline `3d33c6f2`.
- The **encode** (working image to IOSurface planes / device copy) still does
  not write anything on Haswell, so the plane-based CPU composer path remains
  unusable. The presentation above deliberately bypasses it.

The stable baseline is therefore: 0.6.5, the global magenta fallback in
`elk_fs.cpp` (`magenta_all = true`, no long compile), working-image
presentation at 1 Hz, the 1 s working-image probe, the descriptor heap
`[78, 78, 78, 2, 2]`, and the USB `stela.cfg` restored.

## 3. Display path in the current source

`GopScanout` presents DCP frames to the firmware framebuffer; `Staged` writes
rows into a hidden buffer and flips (`engine/display.rs:104`).

- `engine/display.rs:718` `try_present_gpu` never presents: it starts a
  non-presenting working-image probe through `compose_framebuffer` and returns
  `GpuPresent::Declined`, so the CPU keeps the screen.
- `engine/display.rs:759` `flush` runs on the vblank timer: every
  `probe_every = tsc_hz` (1 s, `:560`) it starts a read-back when none is
  pending, and decodes the rows of a completed one to BGRA for the firmware
  framebuffer.
- `engine/gpu/display.rs:214` `compose_framebuffer` / `start_probe` reach the
  working image.
- `metal/device/display.rs:315` `begin_display_read_back` resolves the
  surface's working image (`display_image`: texture, format, base layer,
  layers, extent) and takes the managed-texture `getBytes` copy, not
  `copy_texture_to_buffer` on the display queue.
- `metal/device/resources/read_back.rs:29` `READ_BACK_QUEUE = u64::MAX`; the
  copy is committed there by `begin_image_read_back`.
- `metal/binding.rs:1245` descriptor heap `[78, 78, 78, 2, 2]` (sampled,
  storage, samplers, texel buffers) for the no-`descriptor_indexing` case,
  sized from the 193/196/201 measurements in the comment above it.
- The working image is `R32G32B32A32Sfloat` because Haswell's render-target
  write stores 32-bit components even when the image was declared RGBA16F
  (boot 187/188); the read-back decodes 16-byte texels as full floats.

## 4. Why the guest's own UI is still black

Three separate problems remain, in the order they block each other.

1. **`fixed_frag_lph_cpf` is the UI compositor and compiles slowly.** It is
   Core Animation's generic Vfx compositor and the shader that actually draws
   the UI. ELK takes tens of seconds for its ~42k instructions; the others are
   `attachment_clear_frag_lph`, `BLORP-clear` / `BLORP-copy` and
   `SimpleTextureFragment`.
   - The old fast path ran the trivial allocator for every
     `fixed_frag_lph_cpf` variant and set `allocated = true` even after
     `assign_regs_trivial()` failed. One specialization has more live values
     than Haswell's 128 GRFs at one virtual register each, so `run_fs`
     returned false, `elk_compile_fs` returned NULL, and hasvk reported
     `VK_ERROR_OUT_OF_HOST_MEMORY`: `GPU REFUSED out of memory in operation
     769`, and WindowServer crashed in CoreAnimation until its userspace
     watchdog fired (boots 201–211; `GPU MEMORY ... oom=0`). The `d10384db`
     build uses the trivial allocator only when it fits and otherwise the
     scheduler's allocator, so the OOM is gone (boot 212).
   - The remaining cost: the specialization that does not fit takes
     `optimize 113 s + registers 216 s = 330 s` of slices (boot 212). It is
     backgrounded, so WindowServer survives, but the UI waits ~10 minutes.
   - A compile pinned to the boot CPU took 181 s and starved WindowServer
     (boot 211); the pin is removed and every processor takes the job.
   - Setting the shader aside (magenta) keeps the display alive and proves the
     composite writes nothing else: no other shader fills that storage.
2. **8-bit read-write storage images cannot be read.** Haswell has
   `shaderStorageImageReadWithoutFormat = false`, so a formatless storage
   read has no surface (boot 212: `format 0`). Naming the raw 32-bit format
   fixed the 32F working image (boot 213), but CoreAnimation's tiles are
   `B8G8R8A8_UNORM` (`format 44`), and `isl_is_storage_image_format` is false
   for it: its lowered storage surface is the null state, so the tile reads
   return nothing and the composite output is black. The `ab549a74` build
   routes every read of a read-write texture through its **sampled view**
   (`air_texture.c` `read_texture_deref`: a texel fetch), which any format
   reaches; writes keep the storage image. `nir_opt_access` then has to see
   that no use loads the storage image: its shader-wide `images_read` flag
   would otherwise keep every image readable unless the variable is
   `restrict`. The `969f550f` build marks the image heap variables
   `ACCESS_RESTRICT`, so a write-only storage image takes hasvk's raw
   storage surface (no readable format needed). Boot 215 showed the remaining
   refusals are the imageblock/tile paths, which genuinely read the BGRA8
   attachment. Boot 216's imageblock gap did not remove them. Boot 217's
   `157df4f5` applied the sampled split to `tile_load`/`load_plane` too: the
   `format 44` refusals disappeared and the shader stayed at 22/112 regs,
   but the system engine then faulted at 226.985 s in a Rust BTreeMap write
   (`cr2=0x8`, `image+0x21d169f`) and Stela stopped. The change is reverted;
   the host fault must be understood before the attachment split returns.
3. **The internal kernels cannot write.** Haswell has no
   `bufferDeviceAddress` (`hasvk/anv_device.c`: `has_a64_buffer_access = ver
   >= 8 && softpin`, false on Gen7.5). `load_texels` / `store_texels` and the
   composition kernels in `metal_abi.c` address memory through raw
   `nir_load_global` / `store_global`, which are no-ops here, so the encode
   never reaches the IOSurface planes or the device copy (boot 189). Both the
   `direct` and `copied` paths end in this kernel. This is why the display
   presents the working image directly instead of composing the planes.

## 5. Build and operation

- Build: `./resume-haswell-build.sh` (`cargo xtask gpu nvk --jobs 8` then
  `cargo xtask dist`), with `STELA_VULKAN_INTEL_HASVK=1` (and
  `STELA_VULKAN_AMD=1`). Vulkan drivers land in
  `target/gpu/nvk/vulkan-drivers`: `nouveau`, `intel_hasvk`, `amd`.
  Building a split PR alone is not a working Haswell image: the
  `intel_hasvk` name is only linked by the full tree, while
  `crates/stela-driver-gpu/build.rs` accepts `intel`, so merge #130 and
  #131 (and the patch series, #129) before using this to build a stick.
- Artifact: `target/boot/x86_64-unknown-uefi/release/stela-dist.efi`
  (85,651,968 B, SHA-256 `c59b1eba…` for the store-adopt isolation test;
  the store-writer isolation test is `c2b3415e…`, also 85,654,528 B;
  the tile sampled-read test is `157df4f5…`, which faults at 226.985 s and
  is reverted; the no-imageblock test is
  `de370faa…`; the per-binding access test is `969f550f…`; the sampled-read
  test is `ab549a74…`; the storage-format test is `a98ab6c5…`, 85,658,624 B;
  the allocator test is `d10384db…`, 85,658,112 B; the stable magenta
  baseline is `3d33c6f2…`, 85,657,600 B).
- Write: replace `EFI/BOOT/BOOTX64.EFI` with that file, and set
  `stela_version` in `EFI/stela/setup.json` to the first 16 hex digits of its
  SHA-256. `stela.cfg` and `setup.json` live on the USB stick and are not in
  the repository, so they cannot be checked from the tree.
- When replacing an older stick's loader, also update `stela_release` in
  `EFI/stela/setup.json` to the build's version (for example `0.6.5`);
  changing only `stela_version` leaves the CLI classifying the stick as
  `Older`. `stela_version` and `stela_release` belong to the same swap.
- Diagnostics: `./target/release/stambha log <boot.log> -o <out> -y`
  (`-o` overwrites its target; `log` has no dry run).
  The log is a 16 MiB ring; find `BOOT LOG FILE ... boot=N`.
  `--stop-on-crash` shortens cycles. Stable loaders are kept as
  `target/BOOTX64.EFI.<sha16>.bak`.

## 6. Scope

- Branch `haswell-wip` has upstream **v0.6.5 merged** (`dcfa9e546`). Since
  `v0.6.5`: **51 commits, 199 files (+12967 / -1762)**.
- The local Haswell changes kept across that merge are: 32-bit working images,
  direct working-image presentation, the descriptor heap rebalance, backlight
  power, fault diagnostics, and the session diagnostics from 0.6.5.
- Mesa patch set: **93 patches** (`0001`–`0093`) in
  `third_party/patches/mesa/`, applied by `xtask` on top of series base
  `62733e69`; the submodule work tree is at `42c192d6` (`hasvk: name the
  storage image's format and report a refused binding's image`), recorded in
  `.git/modules/mesa/stela-series`.
- The Mesa gitlink is held at the series base by `xtask`'s `hold_pin`
  (`git update-index --assume-unchanged`, `xtask/src/gpu/fetch.rs:192`), so
  `git status` stays clean while the submodule HEAD differs. That is
  intentional: read the real state with `git -C third_party/mesa log -1`.

## 7. Next work

In order:

1. Find why real fragments of the guest's own prog_data write nothing.
   The boot 217 fault is understood: `sampled_attachment_texel` built its
   tex instruction without `nir_def_init` (fixed in `06a488e2a`), so the
   malformed NIR corrupted the heap; it is not a store or heap bug. What
   remains is that the real shaders output nothing while the whole-shader
   gradient displays (boot 279): the pipeline, binding table and WM/PS
   state all read sane (boots 292-305), so the next discriminator is
   GPU-side tracing of one fullscreen draw rather than more boot cycles.
2. Keep attachment fetches on the storage image. Routing them through the
   sampled view returned zero in every mode (boots 266-267: the view's
   sampled descriptor is always null for attachments), so
   `load_plane`/`tile_load` stay on the storage image, and the attachment
   sampled-read split waits until it can be re-tried with GPU-side
   evidence rather than more boot cycles.
3. Pipeline-store caching works as designed (boots 227-228: the long
   compile is saved and the next boot hits the store without compiling
   again). The open cost is compile *latency* on a cold store, not the
   cache key; the remaining question is only how to keep the guest's
   pipelines usable while a new specialization compiles (item 4).
4. Use the 0.6.5 set-aside/browser mechanisms: `0b12a119c` (two aside
   stacks, `Jobs::startable`), `127952bb6` (`Waited`, 15 s background, draw
   lookup), `8b9cd72e9` (retry a failed background pipeline). The boot 215
   log shows they keep WindowServer alive but `backgrounded=1825` and
   `parked_wait_ms=73s`: the guest goes on without its pipelines for the
   whole compile.

Later, to stop depending on the working-image presentation, the
encode/kernel port is still the main line:

1. Port the internal kernels to **descriptor/SSBO addressing**, a runtime
   implementation of the `BUFFER_ADDRESSES` emulation.
2. Turn the plane/device-copy targets into linear storage images and use
   `image_store` / `image_load`.
3. If needed, implement the runtime for the guest's bindless /
   argument-buffer path.
4. Once the encode can write the planes, the existing CPU composer plus
   `GopScanout` should be able to show the UI.

## 8. Boot-by-boot history (169–212)

- Boot 169 found a separate blocker: WindowServer exhausted the 118 storage
  image descriptors (`storage=113+5/118`) creating a 10-level texture, and
  the guest panicked (black screen, backlight off). Textures that did not
  explicitly request `SHADER_WRITE` now take only their base-level storage
  view, leaving the level count to explicit storage textures.
- Boot 170: the descriptor OOM is gone and the boot ran 8142 s without a
  panic, but WindowServer closes its GPU connection at 580 s after
  3840x2159 `Managed` textures (~100 MB CPU copies) defer and a pipeline job
  stalls for 25 s; hasvk also logs 126 storage-format warnings. The working
  image stays black. Image memory of 32 MiB or more is now allocated in the
  call's turn instead of as a job that holds the compile lock.
- Boot 171: the 4K deferral and job stall are gone, but sampled image
  descriptors ran out (75 of 76) as the Language Chooser made 3840x5xx
  strips; WindowServer and the chooser closed and the guest panicked at
  530 s. The heap now gives sampled images 88 slots, taken from the unused
  sampler and texel-buffer slots.
- Boot 172: the sampled OOM is gone and the boot ran at least 1036 s without
  a panic, but `GPU JOB STALLED operation=0x301` remains: a pipeline compile
  job runs for 50–100 s or more (`ran_us=49676024`, `slices=4017`) while the
  guest PE takes no interrupt, so WindowServer times out and restarts (257,
  329, 458, 531, 608, 705, 844, 1030 s). The working image stays black.
- Boot 174: `ELK FS fixed_frag_lph_cpf took 166672 ms (postprocess 6606,
  v8 160009)`; NIR is 5–6 s but the v8 backend is 150–172 s. Capping the
  optimize loop and one scheduler did not shorten it. WindowServer keeps
  reconnecting; probes stay black. `run_fs` now logs `nir_to_elk`,
  `optimize` and `allocate_registers` separately.
- Boot 175: the 158 s is `optimize 49952` plus `registers 107833`; `nir_to_elk`
  is only 0.5 s. The fixed-fragment shader now runs at most two optimize
  iterations and uses the trivial register allocator, which either fits the
  GRF file (fast) or fails at once.
- Boot 176: the trivial allocator works (registers 1.1–1.3 s), but ELK IR
  optimization still takes 20–53 s; WindowServer reconnects at 254/318 s and
  the guest panics at 320 s. The fixed-fragment shader now skips the ELK IR
  optimization loop entirely and runs only the required lowerings.
- Boot 177: skipping the optimization loop still leaves
  `optimize 97758 ms` in required lowering; the job holds CPU 2 and the guest
  panics at 345 s with `WDT timeout: CPU 2 failed to respond`. The generic Vfx
  shader is enormous (`host_memory.rs`: 42,529 NAK instructions). The next
  candidates are pinning the job to the boot CPU, a fallback shader, or
  letting the compile finish and cache after its caller closes.
- The parked job now runs only on the boot CPU, so a guest PE is not held
  out of its guest. A closed connection keeps one queued compiler job (never
  a backend image/buffer job) so the generic Vfx compile can finish and cache
  for the reconnect. The ELK optimization skip was reverted.
- Boot 178: the WDT timeout is gone, but WindowServer closes its connection
  at 240 s and the guest panics at 242 s with no panic header; no slow ELK
  compile ran and GPU jobs took about a second. Keeping the queued compiler
  job is the likely cause, so that part was reverted; only the boot-CPU
  placement remains.
- Boot 179: no WDT timeout and no panic; the boot CPU ran the generic Vfx
  compile to completion in 173 s and `pipeline.bin` was written at 519 s
  (`compiles=16`). WindowServer still reconnected at 251/312/373/423/472/517 s
  and the guest restarted at 531 s. The next boot may restore the cached
  shader instead of recompiling it.
- Boot 180: the cache did not restore the fixed shader (`restored=6/18`), and
  the 181 s compile ran again. WindowServer reconnected at 250/311/372/431/477 s
  and the guest panicked at 483 s with no header; probes stayed at 0. The
  remaining option is a fallback shader for `fixed_frag_lph_cpf`.
- The fallback replaces that shader's NIR with a minimal fragment shader that
  stores magenta at location 0. Pipeline creation should now be quick; a
  non-black probe would prove the display path, while the rendered content is
  intentionally wrong.
- Boot 181: the fallback removed the 180 s compile and the boot ran to 530 s
  without a panic; probes ran 14 times from 464 s but all were `nonblack=0`.
  The magenta fallback does not reach the display working image, so every
  fragment shader is now replaced with magenta to test the main layer's
  fragment output path.
- Boot 182: with every fragment shader magenta, the probes are
  `nonblack=66048`, `SCANOUT present` is `nonblack=66048`, and the DCP surface
  word is `0x0000ffff` with `nonzero=256/256`. Color now reaches the display
  surface, but the screen is gray vertical stripes: a channel/format/stride
  mismatch between the working image, the CPU decode and the scanout.
- Pixel diagnostics now log the working image's half-float bits
  (`GPU READ PIXEL ... r=0x... g=0x... b=0x...`) and the CPU-composed BGRA
  (`SCANOUT PIXEL ... bgra=[...]`) for the first pixels of the first rows.
- Boot 183: `SCANOUT PIXEL` already alternates blue `[255,0,0,255]` and white
  `[255,255,255,255]` column by column, so the stripes are made in the CPU
  composer / `xr10_row` decode, before the firmware framebuffer. The working
  image dump missed the first completed probe (`n=4`); it now logs `n <= 8`.
- Boot 184: the working image itself is not magenta:
  `GPU READ PIXEL x=0 r=0x0000 g=0x3f80 b=0x0000 a=0x0000`, and odd columns
  have `a=0x3f80`. The fragment fallback therefore does not write this
  surface (a compute/encode path), or the probe reads the mirror array layer
  rather than the rendered one; the CPU stripes decode that green/alpha
  pattern.
- The probe now logs `display_image`'s `base_layer`, `layers` and `extent`,
  to tell the rendered layer from the mirror/encoded layer.
- Boot 185: the raw texel halves are `g=0x3f80` (1.875, not magenta) with the
  alpha alternating 0/1 per column, and `half_to_f32` had a broken exponent
  shift, so the decoded `first` was wrong. The decode is fixed.
- The probe also chose the first COLOR `tested_copy`, which can be the
  R32Uint framebuffer-read copy rather than the RGBA16F working image; a
  `working` flag now selects only the image `extended_working` created. The
  probe logs attachment views and every texture over the surface (views,
  COLOR copies, working images), and `GPU DCP SURFACE` now logs the plane's
  first four words, size and stride.
- Boot 186: the probe reads the right working image (`texture=10 views=1
  working=Some(R16G16B16A16Sfloat)`), but its texels are
  `(0, 1.875, 0, 0/1.875)` — the bits of the fallback's magenta constant
  `0x3f800000` split into two halves, so the immediate was stored without a
  f32→f16 conversion. The plane's words `0x0000ffff/0xffffffff` are the same
  magenta written as RGBA16_UNORM. The fallback now computes the fill from
  `gl_FragCoord` (a runtime value) so the store must convert.
  `0079-runtime-fill-for.patch`.
- Boot 187: the screen changed from 1-pixel stripes to broad vertical colour
  bands, so the fragment output reaches the display. The working image bytes
  read as RGBA32F are exactly the runtime gradient: texel 0 is
  `(1, 0, 1, 1)` and texel 1 is `(1.00098, 0.00098, 1.00098, 1.00098)`.
  The working image is therefore actually `R32G32B32A32_SFLOAT` (16 bytes a
  texel), not the RGBA16F the log assumed; the read-back now uses the image's
  real format and decodes 16-byte texels as full floats.
- Boot 188: reading the raw bytes with the real 16-byte layout shows the
  runtime gradient exactly (texel 0 `(1,0,1,1)`, texel 1
  `(1.00098,0.00098,1.00098,1.00098)`), so Haswell's render target write
  stores 32-bit components although the image was declared RGBA16F. The
  working image, its attachment view and the extended-plane pipeline format
  are now RGBA32F, and the texel kernels read and write its four 32-bit
  channel components as floats.
- Boot 189: the probe reads the real content: `working=Some(R32G32B32A32Sfloat)`,
  `texel=16`, texels 0..3 are `(1,0,1,1)` then the runtime gradient, and the
  probe's first pixel is `[255,0,255,255]` (magenta). The encode writes the
  device copy (`copy=true`), but the CPU composer reads stale guest plane
  words (`0x0000ffff...`), because Haswell's raw stores do not reach guest
  RAM. The screen is the firmware framebuffer, so the GPU-composition path
  is unused. The flush now presents the working image itself every 5 s,
  bypassing the plane/CPU composition; the cursor layer is not composed on
  that path yet.
- Boot 190: the screen shows the working image in a 5 s flash (the repeating
  gradient is the diagnostic fill drawn per guest tile, so `gl_FragCoord`
  restarts each tile). The present now runs at 10 Hz, the stale CPU
  composition no longer replaces the frame, and the fill is a solid magenta
  immediate again (the working image is 32-bit, so it no longer splits).
- Boot 191: a solid magenta screen confirms the working-image path. The
  diagnostic fallback is removed, so the guest's real fragment shaders
  compile and their output is presented through the same path. The cursor
  layer is still not composed on this path.
- Boot 192: without the fallback the ~42k-instruction `fixed_frag_lph_cpf`
  compile runs again (`0x301` held over 30 s), and the 10 Hz 16 MiB
  read-back competes with it for the boot CPU; WindowServer dies and the
  boot stops near 400 s. The read-back is now 1 Hz so the compile can run.
- Boot 193: the 1 Hz change lets `fixed_frag_lph_cpf` finish (36.5 s of GPU
  work), but WindowServer's real shaders exhaust the **sampler** heap at
  27 + 20 of 28, so the kernel panics (no panic header) and Stela powers off
  (black, backlight off). The heap is rebalanced to `[88, 88, 58, 2, 2]`:
  storage images give up entries the boot does not use (3 of 118), and
  samplers get 58.
- Boot 194: the sampler fix holds, but the real `fixed_frag_lph_cpf` compile
  takes ~37 s of GPU work and the guest's watchdog fires (`WDT timeout: CPU 2
  failed to respond`). Only that shader is replaced by the magenta fallback
  again; every other fragment shader is the guest's own.
- Boot 195: no panic and the backlight stays on, but the screen is black.
  The guest plane is zero (`nonzero=0/256`) and the display pass clears the
  working image to `[0,0,0,0]`. Mesa logs `Bound a image to a descriptor ...
  does not have a corresponding SPIR-V format enum` repeatedly: the 32-bit
  working image's raw uint view is read as a storage image by the guest
  shaders, which no longer matches what they expect. The present log now
  prints the first 40 frames' decoded first pixel.
- Boot 196: the working image is still black (`nonblack=0`) and the boot
  black-outs around 180-300 s because WindowServer runs out of **storage
  image** descriptors (87 + 4 of 88) after the sampler rebalance. The heap
  is now `[78, 106, 50, 2, 2]` (storage 106, samplers 50, sampled 78).
- Boot 197: the descriptor heaps hold, with no panic and no WDT, but the
  working image stays fully black. Mesa logs `Bound a image to a descriptor
  ... does not have a corresponding SPIR-V format enum` repeatedly, so the
  real shaders' draws are rejected. The 32-bit working image's raw view no
  longer matches the storage-image form the guest's shaders expect. The
  solid magenta fallback is restored for a stable display until that form is
  fixed in hasvk.
- A size-budget fallback replaces only fragment shaders above 12000 NIR
  instructions (and `fixed_frag_lph_cpf`) with the magenta fill; every
  smaller shader compiles as the guest wrote it. The log names each set-aside
  shader, so the threshold can be tuned.
- Boot 198: the stable fallback build shows a full magenta screen at 367 s
  with no panic, confirming the display path and a usable baseline.
- Upstream v0.6.5 is merged into `haswell-wip`: it brings the background /
  set-aside long pipeline compiles (the fix for the 30 s compile stall that
  tripped WindowServer's watchdog), backlight properties, and the session
  diagnostics. The local Haswell changes (32-bit working images, direct
  working-image presentation, descriptor heap rebalance, backlight power,
  fault diagnostics) are kept.
- The merged tree builds as 0.6.5 (`e5a4177375ae53f0` on the stick). The next
  test is to drop the magenta fallback again: 0.6.5 sets a second long
  pipeline compile aside and backgrounds compiles, which may keep the
  WindowServer watchdog from firing where 0.6.2 did not.
- Boots 201–211 dropped the fallback. The real `spc` variant of
  `fixed_frag_lph_cpf` is the one that fails: every `GPU REFUSED out of
  memory in operation 769` follows `MESA: warning: ELK FS name
  fixed_frag_lph_cpf` and `GPU LONG TURN … vertex=fixed_vert_lph_spc
  fragment=fixed_frag_lph_cpf`, while `GPU MEMORY` stays `oom=0`. The trivial
  allocator refused it (`Ran out of regs on trivial allocator`) and hasvk
  turned the NULL program into `VK_ERROR_OUT_OF_HOST_MEMORY`. Boot 211's
  boot-CPU pin made the same compile take 181 s and WindowServer crashed 14
  times before its 120 s userspace watchdog; boot 210's AP run compiled in
  36.6 s (2899 slices, longest 852 ms) but the guest panicked with
  `WDT timeout: CPU 2 failed to respond` after the compile.
- The next build (`d10384db`, 0.6.5, `magenta_all = false`, Mesa
  `9d728b54`, patch `0092`) makes `fixed_frag_lph_cpf` use the scheduler's
  allocator only when the trivial one does not fit, removes the parked-job
  boot-CPU pin again, and logs the trivial register count plus the ELK
  failure reason. Write it to the stick and boot 212.
- Boot 212: the out-of-memory refusal is gone and WindowServer survives
  (`crashes=0`, no WDT, no userspace watchdog). `ELK FS fixed_frag trivial
  22/112 regs: used` names the fitting specialization; the other takes
  `ELK FS fixed run ... optimize 113023, registers 216096` and finishes at
  583 s. WindowServer and the display probes are up by 622 s. The screen is
  still black because 15 `MESA-INTEL: ... format 0, lowered 0` errors reject
  the real shaders' formatless storage-image reads; every probe is
  `nonblack=0` and `GPU DCP SURFACE ... nonzero=0/256`. The "blackout at
  600 s" is the boot logo giving way to the (still black) WindowServer
  framebuffer; the host keeps running.
- The next build (`a98ab6c5`, Mesa `42c192d6`, patch `0093`) names the raw
  32-bit storage-image format in `metal_abi.c`, runs `nir_opt_access` on the
  AIR shader, and logs the image/view format, extent, usages and binding on a
  refused storage image. Write it to the stick and boot 213.
- Boot 213: the format-0 refusals are gone and WindowServer renders and
  presents (`presented_60s=73`, `GPU TIMES timed=142`, a 64-frame burst at
  ~770 s, MenuBarAgent and Language Chooser up, no panic). The compile takes
  longer this boot (`optimize 126 s + registers 266 s`, finished 677 s). The
  host read-back still logs `nonblack=0`: the remaining refusals are the
  CoreAnimation tiles' BGRA8 read-write storage images (`format 44,
  lowered 1, view 1, image format 44, 1408x128x1, image usage 0x1f, set 0
  index 80`). The 700 s blackout is the boot logo giving way to a
  WindowServer whose host-presented working image is still zero; the user
  pressed the power button at 777 s.
- The next build (`ab549a74`) reads a read-write texture through its sampled
  view (`air_texture.c` `read_texture_deref`) and keeps the storage image for
  writes. Write it to the stick and boot 214.
- Boot 214: the compile finishes at 627 s (`optimize 113 s + registers
  237 s`), WindowServer stays up, and the guest makes 403 timed draws and 57
  presents. The `format 44` refusals remain: `nir_opt_access` only marks a
  variable write-only from its per-variable `vars_read` set when the variable
  is `restrict`, so the storage images were still read and hasvk kept the
  null lowered surface; the tile writes were dropped and the working image
  stayed zero. The user powered off at 771 s.
- The next build (`969f550f`) adds `ACCESS_RESTRICT` to the image heap
  variables, so a storage image no use loads is write-only and takes the raw
  storage surface. Write it to the stick and boot 215.
- Boot 215: `format 44` still refuses at 247/653 s with `lowered 1`, because
  the remaining reads are the imageblock/tile paths (`tile_load`,
  `load_plane`, `tile_store`), not the texture heap. The compile finishes at
  640 s (`optimize 114 s + registers 254 s`); WindowServer is up and the
  guest renders, but at 700.670 s it panics with `WDT timeout: CPU 3 failed
  to respond` and `wdog: panic chipreset` turns the backlight off. The user
  saw the blackout from ~640 s. `GPU JOBS` shows `aside_slices` growing while
  `ran=0`, `backgrounded=1825`, `parked_wait_ms=73325`: 0.6.5's set-aside
  and background machinery works, but a 400 s compile exceeds what it can
  hide.
- The next build (`de370faa`) stops advertising Metal imageblocks and tile
  functions (`compiler.rs` `FEATURES`), so the guest should take a path that
  needs no BGRA8 storage read, and perhaps no 400 s Vfx compile. Write it to
  the stick and boot 216.
- Boot 216: no panic, and WindowServer with MenuBarAgent is up by 296 s
  (`presented_60s=9`), but `format 44` still refuses and the `fixed_frag`
  shader grew (`ELK FS fixed_frag trivial 509/112 regs: register
  allocation`) and compiled again. Every `SCANOUT` was `nonblack=0`; the
  user powered off at 313.8 s. Imageblocks were not the whole story.
- The next build (`157df4f5`) restores imageblocks and applies the
  sampled-read split to `tile_load`/`load_plane`: the attachment's sampled
  view is resolved beside its storage image and reads go through it, so only
  stores use the storage image. Boot 217: the `format 44` refusals are gone
  and `fixed_frag trivial 22/112 regs: used` is back, but at 226.985 s Stela
  stops with `STAMBHA FATAL unexpected x86 exception in the system engine:
  vector=14 error=0x2 rip=... (image+0x21d169f) ... cr2=0x8`, a null write
  in a Rust BTreeMap (`do_merge` is the nearest PDB function), just as
  `PIPELINES saved` runs. `STAMBHA STOPPED code=0x11` cuts the backlight.
  The sampled-attachment commit is reverted (`e2cdd5732`) and the USB is back
  on the stable magenta baseline `3d33c6f2`.
- The next build (`c2b3415e`) restores the attachment sampled-read and stops
  `pipelines::step()`, so the boot no longer serializes the store and no
  `PIPELINES saved` line appears. (Resolved further down: the 226-230 s
  fault was not the store or its caches but the malformed NIR in
  `sampled_attachment_texel`, fixed by `06a488e2a`.) Write it to the stick
  and boot 218.
- Boot 218/219 (the store-writer diagnostic and the stable magenta) both
  faulted at 228.009 s (`cr2=0x8` in the same Rust BTreeMap) because the
  USB's `stela/store/pipeline.bin` held entries from the crashed
  real-shader boots. The file was renamed to
  `pipeline.bin.corrupt-<time>` and the stable magenta loader `3d33c6f2`
  restored.
- Boot 220 (stable magenta, fresh store): ran to 401 s with no
  `STAMBHA FATAL`, `SCANOUT gpu read ... nonblack=66048`,
  `GPU DCP SURFACE ... nonzero=256/256`, and the user powered off. The
  228 s fault is gone; it was the corrupt store, not the stable code.
- Boot 221 (`c2b3415e`, fresh store, writer disabled): `format 44` is gone
  and no `PIPELINES saved` appears, but the same host fault returns at
  230.243 s (`cr2=0x8`, `image+0x21d122f`). The store file was fresh, so the
  trigger is the GPU-side `Store::compiled`/VkPipelineCache merge during the
  `fixed_frag` compile, not the writer.
- The next build (`c59b1eba`) disables `Persisted::adopt` for one boot (no
  store insert, no cache merge). If the fault goes away, the store insert is
  the culprit; if it stays, the attachment sampled-read NIR or the compiler
  is. Write it to the stick and boot 222.
- Boot 222 (`c59b1eba`, fresh store, writer and adopt both disabled): the
  fault remains at 227.974 s (`cr2=0x8`, `image+0x21d06bf`). The store is
  not the trigger; the attachment sampled-read NIR (or the compiler path it
  reaches) is. The attachment sampled-read and the store diagnostics are
  reverted, and the USB is back on the stable magenta `3d33c6f2` with the
  store reset.
- Boot 223 (stable magenta `3d33c6f2`, fresh store): magenta at 233.2 s,
  `SCANOUT ... nonblack=66048` (`[255,0,255,255]`), `DCP nonzero=256/256`,
  `PRESENTS count=7`; no fatal, no WDT, powered off at 409 s.
- The 226–230 s system-engine fault is the attachment sampled-read NIR:
  `sampled_attachment_texel()` inserted its tex instruction without
  `nir_def_init(&tex->instr, &tex->def, nir_tex_instr_dest_size(tex), 32)`.
  `nir_tex_instr_create()` leaves the destination at zero components, so
  `nir_trim_vector()` built malformed NIR and ELK wrote the texel into a
  zero-size destination, corrupting the host heap. The fix is commit
  `06a488e2a`; build `2702a398` is on the USB for boot 224.
- Boot 224 (`2702a398`, real shaders): the 228 s fault is gone. The first
  real `fixed_frag_lph_cpf` compile took 331 s (`ELK FS fixed run took
  331247 ms` at 601.494 s, `fixed_frag` 348391 ms); a host GP fault then
  hit at 606.990 s in `record::segment` -> hasvk `genX_cmd_buffer.c`
  (`image+0x26d165d`, `rax=0`), `STAMBHA STOPPED code=0x11` at 608.257 s.
- Boot 225 (`8458e662`, output-only gradient): `WindowServer` opened the
  accelerator at 211.080 s, but `presented_60s=0` at every 10 s sample
  (118 s to 358 s). The real compiles took 53-58 s each (NIR 5-7 s, ELK
  optimize 25-30 s, registers 20-28 s); `WindowServer` waited, then exited
  at 298.925 s — the ~300 s blackout the user saw. The gradient compiled
  but never presented, so the screen stayed black. `WindowServer`
  relaunched, and at 354.590 s a host GP fault hit in the same hasvk caller
  (`image+0x26d187d`, `rax=0`) just after `GPU REFUSED ... texture usage
  0x10005`; `STAMBHA STOPPED code=0x11` at 356.826 s.
- The output-only gradient cannot answer the black question until a frame
  presents. Build `ea49653c` replaces the whole fragment shader with a
  screen-space gradient in ELK (the fast path the magenta fallback uses),
  so it compiles at once and `WindowServer` can present. A visible gradient
  means the present/read-back path works and the real shader's output is
  the problem; black means the present path itself is broken. The zeroed
  `pipeline.bin` is renamed `pipeline.bin.zero-*` so the boot compiles
  fresh rather than reading a corrupt store.
- Boot 226 (`ea49653c`, whole-shader gradient): the diagnostic worked and
  **the display path is sound**. `WindowServer` opened the accelerator at
  232.3 s; the fallback compiled at once (`ELK FS gradient fallback active`,
  `trivial 13/112 regs`). At 265.242 s `SCANOUT ... sampled=66048
  nonblack=66048 first=Some((0, 0, [0, 0, 64, 255]))` (the gradient's
  bottom-left), `GPU DCP SURFACE ... nonzero=255/256`, `GPU PRESENTS
  count=4 on_boot=1`; at 299.590 s `presented_60s=6`. No fatal through
  320 s (powered off at 318.6 s). The user saw the gradient. So a black
  screen with the real shaders is the shader's own output, not the
  present/read-back path.
- The real-shader blocker is compile latency: the first fixed-shader
  compile (53-58 s) outlives WindowServer's wait, so no real-shader boot
  has presented. Build `ccc485c9` restores the real shaders (the
  output-only gradient is reverted and the whole-shader gradient is off)
  and preallocates a blank 64 MiB `stela/store/pipeline.bin`. Boot 227
  compiles the real fixed shaders while the guest runs; `pipelines::step()`
  commits them to the file (`journals` are power-loss safe). Boot 228 with
  the **same loader** should hit `GPU STORE hits` and present from the
  cache. The store key includes the compiler build identity, so do not
  rebuild or change the loader between the two boots.
- Boot 227 (`ccc485c9`, real shaders, blank store): the store plan works —
  `PIPELINES saved bytes=... generation=1..10 while running`, the 331 s
  compile finished at 586.681 s and was saved (generation 10, 604.784 s).
  `STAMBHA FATAL` at 607.289 s (`image+0x26d165d`, `rax=0`) just as the
  first real draws recorded; `STAMBHA STOPPED code=0x11` at 609.086 s.
  `WindowServer` exited at 295.936 s and 355.936 s while waiting.
- Boot 228 (`ccc485c9`, cache hit: `stored=4040459 generation=10`,
  `GPU STORE hits=12` at 63.927 s, `hits=7` at 224.085 s): no long compile
  and no fatal in the observed window, but the screen stayed black.
  `SCANOUT ... nonblack=0 first=None`, `GPU DCP SURFACE ... nonzero=0/256`,
  and the `format 44 ... lowered 1` errors repeat at every submit. The
  guest presented (`GPU PRESENTS count=8`), so the working image the host
  reads is still zero.
- Root cause found in `device/queue.rs`: the local Haswell patch bound
  `ResourceId::NULL` for every viewed color attachment (to save storage
  heap slots), so the real fragment shaders' storage writes went to the
  null descriptor and were discarded. The ELK whole-shader replacements
  (magenta, gradient) bypass that path (framebuffer output), which is why
  they showed. Build `592d53d6` restores `attachment_storage()` for viewed
  attachments, falling back to null only when the heap cannot give a
  descriptor, and hasvk falls back to the typed storage surface when the
  lowered surface is null (BGRA8 views have none), instead of discarding
  BGRA8 storage writes. Mesa patch `0096`.
- Because the compiler build identity changes, boot 229 recompiles (~331 s,
  black at ~300 s, possibly the 607 s fault after the save); boot 230 with
  the same loader should hit the cache and show the real UI.
- Boot 229 (`592d53d6`, compile boot): `format 44` errors are gone (the
  hasvk typed-surface fallback works). The long compile finished at
  580.744 s and was saved (generation 21, 585.586 s), but `STAMBHA FATAL`
  still hit at 585.565 s (`image+0x26d1728`, `rax=0`) just as the first
  real draws recorded; `STAMBHA STOPPED code=0x11` at 587.643 s.
- Boot 230 (`592d53d6`, cache hit: `stored=4040459 generation=21`): no
  `format 44`, no fatal. The first WindowServer (pid 149) crashed at
  235.053 s as its first pipelines were created; the second (pid 225)
  opened the accelerator at 236.588 s. First presents at 260.700 s
  (`GPU PRESENTS count=5` by 266.276 s) but `SCANOUT ... nonblack=0`.
  At 259.179 s another fixed-frag specialization (`trivial 352/112 regs`)
  was still compiling in the background when the user powered off at
  269.595 s — about 30 s after WindowServer opened. In boot 213 the guest
  only began presenting content at ~700 s, so boot 230 was too short to
  judge. It needs a long run (~800 s) on the same loader.
- Boot 231 (`592d53d6`, cache hit, long run): WindowServer opened at
  205.455 s without crashing; MenuBarAgent at 276.148 s and Language
  Chooser at 323.993 s came up, `presented_60s=8` at 294.012 s and `=4`
  at 354.010 s, but every `GPU DCP SURFACE` stayed `nonzero=0/256` and
  the screen stayed black. A further fixed-frag specialization
  (`trivial 45844/112 regs`) compiled for 420 s (finished 690.648 s);
  WindowServer exited at 414.012 s, 474.010 s, 534.012 s and 654.012 s
  while waiting for it. `STAMBHA FATAL` at 695.728 s (`image+0x26d1728`,
  `rax=0`) just as that pipeline was first used, `STAMBHA STOPPED
  code=0x11` at 697.648 s — the ~11-minute backlight-off blackout the
  user saw. No `format 44` errors.
- Build `6967ee51` re-applies the output-only gradient (fragment color
  outputs replaced after blending, in both the storage-attachment and
  direct paths) on top of the attachment-view restoration, to split
  "storage writes/descriptors still broken" from "the real shader's
  inputs are zero". Boot 232 recompiles (new compiler identity); boot
  233 with the same loader presents from the cache.
- Boot 232 (`6967ee51`, gradient compile boot): the gradient compiles in
  37-47 s per specialization (dead-code elimination past the replaced
  output); saved through generation 36 at 332.977 s, then the same
  `STAMBHA FATAL` (`image+0x26d1948`, `rax=0`) at 334.872 s on first use
  of the newly compiled pipeline; `STAMBHA STOPPED` at 337.015 s.
- Boot 233 (`6967ee51`, cache hit): WindowServer opened at 201.828 s, but
  at 242.597 s storage image descriptors ran out (`storage=77+5/78`,
  sampled 53+4/78, samplers 8+0/78; `GPU REFUSED ... a texture of format
  30/115: out of memory`). Every WindowServer restart (149, 255, 269,
  273, ...) crashed the same way, descriptor counts only rose, and at
  526.106 s the userspace watchdog panicked (`RESET after panic` at
  528.536 s) — the reboot the user saw. No gradient reached the screen:
  the first presents (244.242 s) were still zero. The attachment views
  restored in `592d53d6` plus per-level shader storage views exceed the
  old 78 storage slots; boot 231 only escaped by stalling on compiles.
- Build `26633851` rebalances the no-descriptor-indexing heap to
  sampled 64, storage 128, samplers 40, texel buffers 2+2 (236 of the
  238 binding-table entries). Boot 234 recompiles (new identity; the
  gradient compiles fast); boot 235 with the same loader is the
  storage-path gradient test.
- Boot 234 (`26633851`, compile boot): gradient compiles saved through
  generation 45; `STAMBHA FATAL` at 311.907 s (`image+0x26d1948`) on first
  use of a newly compiled pipeline, `STAMBHA STOPPED` at 313.953 s, and
  the guest WDT panicked at 322.542 s (CPU 3 unresponsive).
- Boot 235 (`26633851`, cache hit): no descriptor OOM (the rebalance
  works), WindowServer/MenuBarAgent/Language Chooser all up,
  `presented_60s=711` at 356.282 s and `=3186` at 476.278 s — but every
  `GPU DCP SURFACE` still `nonzero=0/256` and no gradient appeared, so
  the storage writes still do not reach the working image. `STAMBHA
  FATAL` at 516.972 s (same rip) when a specialization compiled in this
  boot (finished 363.634 s) was first used; `STAMBHA STOPPED` at
  518.650 s, WDT panic at 527.140 s. The user saw black (backlight on)
  from 185 s and backlight-off at ~8 minutes.
- Likely remaining break: a single-sample render target's image is
  immutable (no raw format in view_formats), so device
  `attachment_storage()`'s raw-view creation fails and the pass binds
  null again. Build `f60f1f9d` admits the raw view for single-sample
  render targets at image creation (`resource.rs`), keeping the
  gradient diagnostic. Boot 236 recompiles; boot 237 is the test.
- Boot 236 (`f60f1f9d`, compile boot): cache hits from boot 235 (Rust-only
  change, same Mesa identity), one new specialization saved generation
  49 at 265.300 s; `STAMBHA FATAL` at 289.861 s (`image+0x26d1928`),
  `STAMBHA STOPPED` at 291.463 s. User powered off at 296.818 s.
- Boot 237 (`f60f1f9d`, cache hit): no OOM, WindowServer/MenuBarAgent/
  Language Chooser up, `presented_60s=871` at 354.596 s and `=2187` at
  414.593 s, but every working-image read still `nonzero=0/256` — no
  gradient from the output-only diagnostic, mutable raw views notwithstanding.
  `STAMBHA FATAL` at 418.786 s (same rip), `STAMBHA STOPPED` at
  420.709 s (~7 min; the user's backlight-off blackout; no later lines fit
  the ring).
- Build `87c9893d` adds a rate-limited hasvk log of the storage surface
  chosen per binding (chosen/lowered/typed offsets) to split "descriptor
  still null" from "ELK access mismatch". Boot 238 recompiles; boot 239
  is the measured run.
- Boot 238 (`87c9893d`, compile boot): the new `STELA bind` log answered
  the descriptor question — every storage binding records with a real
  surface (typed offsets nonzero; lowered=1 finds lowered surfaces, and
  BGRA8 falls back to typed). Descriptors are not null. Saved through
  generation 60 at 342.484 s; `STAMBHA FATAL` at 344.189 s was *in the
  diagnostic log itself* (`image+0x26d3072`, vector 14): it dereferenced
  `desc->image_view->image` for a freed view.
- Boot 239 (`87c9893d`, cache hit): sampled descriptors ran out at
  63 of 64 (`storage=106+85/128`, samplers 8) at 257.765 s; WindowServer
  crashed repeatedly (restarts to 12 by 594.270 s) while descriptor
  counts only rose. No fatal through 642.659 s; user powered off. No
  gradient (draws timed only at 234-254 s), working image still zero.
- The recurring record fault (boots 224/225/227/229/231/235/236/237,
  `rax=0` in hasvk cmd-buffer recording) is the same dangling view: a
  freed heap slot keeps its destroyed `anv_image_view` until reuse, and
  recording a pipeline whose binding table covers the slot dereferences
  it (in the format-44 error branch's extent reads). Build `8b9af059`
  writes the null descriptor back on release (`device.rs`), drops the
  diagnostic log (Mesa patch `0098`), and rebalances the heap to
  sampled 80, storage 112, samplers 40. Boot 240 recompiles; boot 241
  is the measured run (gradient still in).
- Boot 240 (`8b9af059`, compile boot): **no `STAMBHA FATAL`** — nulling
  freed descriptors on release (and dropping the diagnostic log) fixed
  the recording fault. Compiles saved through generation 78 (431.907 s
  `STAMBHA POWER-OFF code=0x17` after the user's double power-button
  press at 429.262 s). No OOM. WindowServer/MenuBarAgent/Language
  Chooser up by 405.490 s, `presented_60s=16` at 417.795 s. Working
  image still zero; no gradient.
- Boot 241 (`8b9af059`, cache hit): ran 1501.056 s to the user's power
  button at 1498.524 s with **no FATAL and no OOM** — the stack is
  stable. More pipelines compiled in-boot (backgroundFragment,
  fadeFragment, textFragment at 597-599 s; glass_background_sdf at
  636.559 s; the 420 s-class fixed compile finished 672.594 s), saved
  through generation 102. Draws timed only at 212.407 s (3 draws to a
  1408x128 tile) and 763.635 s (1 draw to 1366x768); WindowServer
  presented thousands of frames with no timed draws between, exited at
  712.214 s after Language Chooser crashed at 697.485 s, and then sat
  idle (`presented_60s=0`) presenting the same surface to swap 10079.
  SCANOUT working-image read-backs completed only 5 times (last at
  333.230 s, still `nonblack=0`); later reads stay pending. Every
  `GPU DCP SURFACE` planes read is `nonzero=0/256`. No gradient appeared
  on screen at any point.
- Remaining: the real (and gradient-diagnostic) fragment writes never
  reach the working image the host reads back, and read-backs stop
  completing after ~333 s. Next candidates: ELK lowered-storage access
  format vs bound view format mismatch discarded by the GPU, binding
  table offset mismatch for heap arrays, or the encode/read-back queue
  stalling behind compile work. The framebuffer-output path (whole-shader
  replacement, boot 226) is proven good; a Haswell-only bypass that
  forces direct outputs (no storage attachments) is the fallback if the
  storage access itself is at fault.
- Boot 242 (`5f01ff07`, compile boot): formatless heap images. Saved
  through generation 115; storage descriptors briefly exhausted at
  111/112 at 382.340 s (two Managed texture refusals, recovered). No
  FATAL; user powered off at 443.365 s. No gradient.
- Boot 243 (`5f01ff07`, cache hit): ran 1094.072 s, no FATAL, no OOM.
  Language Chooser crashed at 615.616 s; session idle thereafter
  (`presented_60s=0` from 716.064 s). Working image still zero
  everywhere; the formatless experiment did not fix the writes.
- Build `87ad88b2` logs the chosen surface state's address and first
  words at recording (rate-limited; Mesa patch `0099`) to split a bad
  state fill/relocation from a bad ELK access. Boot 244 recompiles;
  boot 245 is the measured run (gradient still in).
- Boot 244 (`87ad88b2`, compile boot, user checked after this boot):
  the `STELA surf` log shows sane surface states for every storage
  binding (plausible base addresses, widths/heights in the pitch words,
  formats as bound) — the state fill is not the bug. No FATAL/OOM;
  WindowServer exited and relaunched during compiles (exits to 7 by
  959.721 s), still no gradient on screen.
- Build `eb416701` drops the surface log (Mesa patch `0100`) and, on
  HASWELL architecture only, makes no storage attachments
  (`pipeline::storage_attachments` returns all-None): fragment outputs
  go to the framebuffer with blend-unit blending (the boot-226-proven
  path), and [[color(n)]] reads return zero as a missing attachment
  does. The output-only gradient diagnostic stays in, so boot 246
  (compile) / 247 (cache) should show the gradient if the bypass
  works. Tile pipelines keep their storage attachments.
- Boot 245 (`eb416701`, compile boot, bypass): WindowServer crashed
  once before opening (226.903 s), relaunched; compiles saved through
  generation 173. Storage descriptors briefly exhausted at 111/112
  (422.341 s, one Managed texture refused). No FATAL. No gradient.
- Boot 246 (`eb416701`, cache hit): draws executed (1366x768 at
  244.951 s and 325.088 s) but no gradient appeared and working reads
  stayed zero. At 242.336 s the working read-back was refused once
  (`a turn at the busy GPU service`) and every later present fell back
  to the planes copy (zero); at 525.786 s the device was lost in a
  VTMTSComputeFunction dispatch, reopened at 536.151 s, and
  WindowServer/Language Chooser crashed at 539.473 s. Ran to 656.292 s
  (user power button).
- Build `310b2d62`: gradient diagnostic removed (real outputs again,
  still bypassed to the framebuffer on HASWELL), and a busy refusal no
  longer latches the display onto the planes copy — the working image
  is retried at the next present (`display.rs`). Boot 247 recompiles;
  boot 248 is the real-UI test.
- Boot 247 (`310b2d62`, compile boot, gradient removed, bypass kept):
  real fixed compiles saved through generation 191 (595.004 s); no
  FATAL/OOM. Working read-back refused busy once at 576.575 s; user
  powered off at 601.367 s. No visible output.
- Boot 248 (`310b2d62`, cache hit): WindowServer/MenuBarAgent/
  Language Chooser up, `presented_60s=1085` at 419.009 s, draws timed
  at 219.167 s (tile) and 239.173 s (1366x768), but only 3 working
  read-backs completed (237.923-241.035 s, all zero) and the screen
  stayed black. At 616.355 s a new host fault (`image+0x1aace15`,
  `rep stosb` bytes, `rax=0`) stopped the engine (`STAMBHA STOPPED`
  616.399 s) — the ~9.5-minute panic the user saw.
- Remaining suspect now: texture/sample accesses themselves. The
  whole-shader ELK diagnostic (no texture reads) reaches the screen
  (boot 226); every real shader, which samples textures, outputs
  black/transparent — consistent with sampled-image/sampler binding
  table accesses returning zero on hasvk/Gen7.5. Next: host-side ELK
  inspection of a tex/sampler shader (no boots) before the next build.
- Boot 247 (`310b2d62`, compile boot): compiles saved through
  generation 191; no FATAL/OOM; user powered off at 601.367 s. Working
  read-back refused busy once (576.575 s) as before.
- Boot 248 (`310b2d62`, cache hit, real outputs via bypass): session
  up (WindowServer/MenuBarAgent/Language Chooser), draws timed at
  219.167 s (tile) and 239.173 s (1366x768), `presented_60s=1085` at
  419.009 s, but only 3 working read-backs completed (all zero) and the
  screen stayed black. A new host fault at 616.355 s (`image+0x1aace15`,
  `rep stosb` bytes, `rax=0`, `cr2=0x5d8af54`) stopped the engine —
  the ~9.5-minute panic the user saw.
- Host-side ELK review: heap binding-table indices line up between
  apply_pipeline_layout and recording (offsets 2/82, sampler table
  placed, no overflow in logs); sampled reads and storage writes are
  the remaining suspects because the texture-free ELK diagnostic
  (boot 226) reaches the screen while real shaders do not. Build
  `7e9fa69d` dumps ELK assembly for attachment_clear only (Mesa patch
  `0101`). Boot 249 (compile) is enough to read the dump.
- Boot 249 (`7e9fa69d`, compile boot): the attachment_clear ELK dump
  (236.456-258.671 s) is sane — two RT writes (Surface 0 and LastRT
  Surface 1), no texture or storage accesses to fault. No FATAL/OOM;
  user powered off at 466.786 s (`STAMBHA POWER-OFF code=0x17`).
- Build `388639f5` dumps SimpleTextureFragment instead (it samples a
  texture through the heap; Mesa patch `0102`). Boot 250 (compile) is
  enough to read the dump; power off after ~450 s.
- Boot 250 (`388639f5`, compile boot): SimpleTextureFragment never
  compiled before the user powered off at 558.637 s (fixed specializations
  still compiling), so no dump. The ESP's `setup.json` was found filled
  with 0xFF afterwards (host write racing the boot?) and restored from
  the recorded content with the new build's version.
- Build `e0762b49` also dumps the first fixed_frag_lph_cpf compile
  (Mesa patch `0103`). Boot 251 (compile) is enough for the dump;
  power off after ~700 s.
- Boot 250 (`388639f5`, compile boot): SimpleTextureFragment never
  compiled before power-off at 558.637 s. No FATAL/OOM noted.
- Boot 251 (`e0762b49`, compile boot): dumps captured — first
  fixed_frag compile at 232.231 s (SIMD8, 19 instructions, trivial
  variant) and SimpleTextureFragment SIMD8/16/32 at 686.681/801.184/
  908.179 s. The blit shader's first three sends are untyped surface
  reads at constant Surface = 194 (the uniform texel buffer binding's
  first entry with counts [80,112,40,2,2]) at byte offsets taken from
  a payload register, extracting ID fields before indirect sampler
  sends; later sends are indirect sampler/dp-data. Surface 194 being
  slot 0 (the null texel buffer unless the recorder rewrites it per
  draw) is now the prime suspect for every texture argument reading
  as zero. Ran past 1014.716 s (user power-off mid-dump); no FATAL in
  the captured lines.
- Boot 251 (`e0762b49`, compile boot): dumps captured. fixed_frag's
  first compile (232.231 s) is a 19-instruction trivial variant;
  SimpleTextureFragment SIMD8 (686.681 s) begins with three untyped
  surface reads at constant Surface = 194 — the reserved global BTI
  (2 + 80 sampled + 112 storage placed before it) — at ArgumentTable
  offsets 496 (textures), 1520 (samplers), 1648 (attachments) and
  1824 (dirty), extracting resource IDs before indirect sampler
  sends. The global entry was computed by offset arithmetic against
  the device surface pool instead of copying the state into the
  binding table block like every other surface; if that arithmetic
  misses, every argument reads as zero and every texture resolves to
  slot 0. Build `18aa7f9c` copies the global surface state into the
  block (Mesa patch `0104`, dumps removed). Boot 252 recompiles;
  boot 253 is the test (real outputs, bypass still on).
- Boot 252 (`18aa7f9c`, compile boot): saved through generation 242;
  no FATAL/OOM; user powered off at 626.949 s.
- Boot 253 (`18aa7f9c`, cache hit): session up,
  `presented_60s=2409` at 416.418 s (user input first seen then,
  `last_input_s=10`), draws timed at 226.535/236.538 s, but only one
  working read-back completed (241.787 s, zero) and the screen stayed
  black to 647.235 s. `GPU READ refused: OutOfMemory` once at
  354.132 s. The global-surface copy did not change the outcome.
- Build `58a57af3`: a pending working read-back that never signals no
  longer blocks every later probe — after 300 probes it is released
  and reissued (`display.rs`), on top of the busy-refusal retry. Boot
  254 recompiles (Rust-only change same Mesa identity? air_to_nir is
  unchanged, display.rs is boot code — pipeline store key is the Mesa
  build identity, so cache hits are expected); boot 254 may present
  from cache directly. Watch for the UI from ~240 s.
- Boot 254 (`58a57af3`, cache hit, read-back give-up): still black.
  Only two working read-backs completed (232.957 s serial 5, 235.069 s
  serial 9, both zero); every later read stays pending in the log
  (n=600 at 279.940 s, n=1200 at 325.117 s, n=1800, n=2400) even with
  the 300-probe give-up, and no `SCANOUT present` line ever appears —
  presents keep coming from the zero planes copy. Session itself was
  healthy (`presented_60s=3343` at 414.388 s) to 672.542 s.
- Build `ee42816a` disables the HASWELL storage bypass again (the
  global-surface copy was only ever tested with it on, boots 253-254),
  keeping the copy, the null-on-release fix, the heap rebalance and
  the read-back give-up. Boot 255 recompiles (Rust change, same Mesa
  identity — cache hits expected); boot 255/256 watch for the UI.
- Boot 255 (`ee42816a`, storage path restored + global copy): cache
  hits from boot 254's store (generation 279) plus in-boot compiles
  saved to generation 288; WindowServer exited 5 times waiting for
  compiles (295.554-595.562 s), session up by 715.554 s. Working
  read-backs completed at 657.947-663.170 s (serials 7-15) and
  882.967 s (serial 129), all zero; screen black to the user's
  power-off at 1303.900 s. No FATAL/OOM.
- Host-side: argument-table reads go through the reserved global BTI
  (Surface=194 in the SimpleTextureFragment dump) at ArgumentTable
  offsets 496/1520/1648/1824; chunk addresses come from
  vkGetBufferDeviceAddress (hasvk returns the softpin BO offset
  although the feature bit is off). Build `784bac9a` dumps only send
  instructions of fixed_frag_lph_cpf and SimpleTextureFragment
  (Mesa patch `0105`) to compare message surface/sampler indices
  against the recorded binding table. Boot 256 (compile) suffices;
  power off after ~700 s.
- Boot 256 (`784bac9a`, compile boot, sends-only dumps): fixed_frag
  variants captured are small (19-444 instructions, 1-17 sends, no
  spills); their sends are untyped surface reads at constant
  Surface 81/82 (argument/global reads under those placements) and RT
  writes — structurally sane, no texture sampler sends in them. The
  large 300 s-class fixed compile had not finished by power-off at
  980.413 s (mid-dump of a later shader). No FATAL/OOM in captured
  lines; screen stayed black.
- Boot 257 (`784bac9a`, cache boot): WindowServer cycled through 10
  exits waiting for two large fixed compiles (403913 ms and 419720 ms,
  finished 1054.378 s and 1070.588 s); only tile/fullscreen initial
  draws timed, working image still zero, screen black. The sends
  dumps for those compiles were thinned out of the 16 MiB ring
  (NIR printing flooded it). Build `b5ae37ce` keeps NIR out of the
  sends dump (Mesa patch `0106`). Boot 258 (compile) should capture
  the large variant's sends; power off after ~1100 s.
- Boot 258 (`b5ae37ce`, compile boot, sends-only dumps): captured the
  large fixed variants (66671 instructions, 1393 sends, 577 spills at
  672.814 s; 68029 instructions, 1398 sends, 743 spills at 975.020 s)
  and SimpleTextureFragment. Sends are structurally sane: argument
  reads at Surface = 194 (global), DC oword reads at various BTIs
  (some 245-248 constants, above the ~198 placed entries — under
  investigation as scratch/descriptor-load encodings), RT writes
  present, no sampler sends in the large fixed variant (texel-fetch
  DC reads instead). Samplers briefly exhausted at 858.103 s
  (39+35/40, one refusal). Screen still black; user powered off at
  3754.573 s during a later dump.
- DC oword reads with bti 245-248 in the large fixed variant are
  scratch/uniform-pull encodings (gfx7 scratch messages carry no BTI;
  pull-constant surf_index comes from ubo_range->block), not binding
  table overflows. No smoking gun in the dumps: argument reads land
  on the global surface at the right ArgumentTable offsets, RT writes
  are present, and no sampler sends exist in the large fixed variant
  (texel-fetch DC reads instead). Remaining suspects are runtime
  values (IDs/sampler states/interpolants), invisible in dumps.
- Boot 257 (`784bac9a`, cache boot): WindowServer cycled 10 exits
  waiting for two large fixed compiles (403913 ms and 419720 ms,
  finished 1054.378 s and 1070.588 s); sends dumps thinned out of the
  ring. Screen black throughout.
- Boot 258 (`b5ae37ce`, compile boot, sends dumps): large fixed
  variants captured (66671 instructions/1393 sends/577 spills at
  672.814 s; 68029/1398/743 at 975.020 s). Sends are argument reads at
  Surface = 194, DC oword reads, RT writes; no sampler sends in the
  large fixed variant. DC bti 245-248 are scratch/pull encodings, not
  binding-table overflow. Still black to 3754.573 s.
- Build `0387720f` (user chose runtime-value visualisation): texture
  reads and samples now return the heap slot they index as a colour
  (in `air_texture.c`), on the storage path with the global copy.
  Non-black scanout then proves argument IDs reach shaders and draws
  land; all-zero proves IDs read as zero or fragments never write.
  Boot 259 recompiles; boot 260 is the test.
- Boot 259 (`0387720f`, compile boot, ID-colour diagnostic): compiles
  saved to generation 348; diagnostic log at 230.899 s. Working
  read-backs (759.861-762.681 s) all zero; user powered off at
  774.500 s. No FATAL/OOM.
- Boot 260 (`0387720f`, cache hit): still pitch black. Working reads
  completed at 235.505-239.626 s (serials 5-12), all zero; later reads
  stuck pending despite the give-up. One `GPU READ refused:
  OutOfMemory` at 388.558 s. User powered off at 552.546 s.
- Build `8330843b`: the HASWELL bypass is back on (framebuffer
  outputs, the boot-226 path) and sampler slot indices join the
  colour (green = sampler index >> 8). Boot 261 recompiles; boot 262
  tests whether sampled ID colours reach the screen at all.
- Boot 261 (`8330843b`, compile boot, ID colours + bypass): compiles
  saved to generation 412; diagnostic log at 216.334 s. No FATAL/OOM.
  User powered off at 1346.319 s.
- Boot 262 (`8330843b`, cache hit): still pitch black. Only three
  working read-backs completed (241.732-243.860 s, all zero), one
  `GPU READ refused: OutOfMemory` at 354.976 s; ID colours never
  appeared, so either argument IDs read as zero, fragments discard,
  or outputs/read-backs never land. Build `1ffe8b0f` makes every
  texture read/sample return constant opaque green instead (tex
  sends still execute), on the bypass path. Boot 263 recompiles;
  boot 264 tests fragment execution end to end.
- Boot 263 (`1ffe8b0f`, compile boot, constant green): ID-colour cache
  pipelines drew at 236.456/246.460 s; the green diagnostic first
  translated at 595.504 s, after which draws were skipped pending
  compiles (skipped_draws=138 at 649.569 s). Working reads at
  244.957-247.089 s and 592.410 s all zero. User powered off at
  656.273 s.
- Boot 264 (`1ffe8b0f`, cache hit): fullscreen draw window ending
  244.983 s, scanout completes only at 235.939/237.067 s (before it);
  user powered off at 262.138 s — too early to judge the green.
  Boot 265 (same loader) should wait the full 10 minutes.
- Boot 265 (`1ffe8b0f`, cache hit, constant green): fullscreen draw
  timed at 315.167 s (1 draw among 291 submits) and tile draws at
  214.905 s, but working reads at 363.398 s (serial 2026) and earlier
  all zero — constant green never appeared. Descriptor OOMs grew
  (storage 306.536 s, sampled 79/80 at 720.029 s). A new host fault
  at 790.107 s (`image+0x32fb885`, `rax=0`, `cr2=0x198`) stopped the
  engine (`STAMBHA STOPPED` 791.556 s, device lost 801.091 s) — the
  ~9-minute backlight-off blackout.
- Boot 265 (`1ffe8b0f`, cache hit, constant green + bypass): still
  pitch black. Draws execute (tile at 214.905 s, fullscreen at
  315.167 s among 291 submits) and `GPU EXTENDED` shows encode
  dispatches stamped/copied per surface, but every working read-back
  (232.718-234.944 s, 363.398 s serial 2026) is zero and planes stay
  zero. Descriptor OOMs at 306.536 s (storage 103/112) and 720.029 s
  (sampled 79/80). Host fault at 790.107 s (`image+0x32fb885`,
  `rax=0`, `cr2=0x198`), `STAMBHA STOPPED` 791.556 s, device lost
  801.091 s — the user's ~9-minute backlight-off. `stamped` in
  GPU EXTENDED is host dispatch accounting, not proof fragments ran.
- Boot 265 (`1ffe8b0f`, cache hit, constant green + bypass): still
  pitch black. Draws at 214.905 s (tile) and 315.167 s (fullscreen)
  executed but working reads at 363.398 s stayed zero; descriptor
  OOMs at 306.536 s and 720.029 s; host fault at 790.107 s
  (`image+0x32fb885`, `rax=0`, `cr2=0x198`) — the ~9-minute
  backlight-off. `stamped` in GPU EXTENDED is host dispatch
  accounting, not proof fragments ran.
- Build `65665b5a`: storage attachments back on (bypass off again)
  and attachment fetches (load_plane/tile_load) go through the
  storage image instead of the sampled view whose descriptor is
  always null for attachments — the last fetch path that returned
  zero in every mode. Constant-green diagnostic stays. Boot 266
  recompiles; boot 267 tests.
- Boot 266 (`65665b5a`, compile boot, storage fetch + green): compiles
  saved to generation 467; diagnostic first translated at 640.757 s.
  Storage descriptors exhausted at 360.935 s (111/112, Managed texture
  refusals, recovered). Screen black to 1012.483 s (user check).
- Boot 267 (`65665b5a`, cache hit): first WindowServer crashed at
  215.338 s, second opened 225.817 s. Draws timed at 240.443 s (tile)
  and 260.450 s (fullscreen); green never appeared. Sampled
  descriptors exhausted at 633.996 s (79/80) with a refusal cascade
  (WindowServer crash 637.909 s). User powered off at 748.930 s.
  Attachment-fetch-through-storage did not change the outcome.
- Boot 258 large-variant sends analysed host-side: DC oword reads with
  bti 245-248 are gfx7 scratch/uniform-pull encodings (scratch uses
  MRF headers, pull surf_index from ubo_range->block), not binding
  table overflow. Argument reads land on Surface 194 at the right
  ArgumentTable offsets; RT writes present; no sampler sends in the
  large fixed variant (texel-fetch DC reads at sane BTIs 56/76/77,
  121/122). URB/varying setup and native sampler creation are
  upstream-standard. No smoking gun in dumps; runtime values remain
  the suspect but are invisible without GPU tracing.
- DC oword reads with bti 245-248 in the large fixed variant are
  gfx7 scratch/uniform-pull encodings, not binding-table overflow.
  URB/varying setup and native sampler creation are standard.
- Build `3f3da29e`: the green diagnostic also forces residency=0
  (resident) in `resident()`, so a sparse miss code from a failing
  tex send cannot discard fragments after the colour replacement.
  Boot 268 recompiles; boot 269 tests.
- Boot 268 (`3f3da29e`, cache hit): no retranslation happened (no
  diagnostic log line), so the residency forcing was untested;
  storage descriptors exhausted at 249.034 s (111/112). User powered
  off at 553.920 s.
- Boot 269 (`3f3da29e`, cache hit): draws at 243.196/333.754 s, still
  black; one read-back OOM refusal at 325.454 s. User powered off at
  426.382 s.
- The pipeline store was renamed aside (`pipeline.bin.pre269-*`) and a
  blank 64 MiB store recreated, forcing full retranslation with the
  residency forcing active. Boot 270 recompiles (long); boot 271 is
  the green test.
- Boot 270 (`3f3da29e`, full recompile after store reset): diagnostic
  active from 226.292 s; compiles saved to generation 467+; tile draw
  at 258.949 s and fullscreen window at 829.582 s; working reads zero;
  user powered off at 1357.742 s. Storage descriptors exhausted again
  at 360.935 s (111/112).
- Boot 271 (`3f3da29e`, cache hit): draws at 234.698/244.699 s, green
  still absent; sampled descriptors exhausted at 757.864 s (79/80)
  with a refusal cascade and WindowServer crash at 761.019 s. User
  powered off at ~880 s.
- Residency forcing (boot 270 fresh compiles) changed nothing.
  Remaining suspects: vertex rasterization (positions/interpolants
  from buffer reads), depth self-tests on copies in storage mode, or
  RT/store addressing — all invisible in dumps. 271 boots in, the
  display remains black while the system runs stably to Language
  Chooser. Next step would need GPU-side tracing (aub/command dump)
  rather than more boot cycles.
- Boot 266 (`65665b5a`, compile boot, storage fetch): diagnostic at
  640.757 s; storage descriptors exhausted at 360.935 s (111/112);
  user powered off at 1012.483 s. Still black.
- Boot 267 (`65665b5a`, cache hit): first WindowServer crashed at
  215.338 s; draws at 240.443/260.450 s; sampled descriptors exhausted
  at 633.996 s (79/80) with a refusal cascade. User powered off at
  748.930 s. Still black.
- Boot 268/269 (`3f3da29e`, residency forcing): cache hits only, no
  retranslation (diagnostic log absent), still black.
- Boot 270 (`3f3da29e`, full recompile after store reset): diagnostic
  from 226.292 s; fullscreen draws at 829.582 s; still black to
  1357.742 s. Boot 271 (cache): black to ~880 s.
- Build `f6e3a49e`: bypass back on, and ELK inserts a green-square
  early-out at fixed_frag entry (Mesa patch `0107`) — if fragments
  execute at all, a green square top-left must appear. Boot 272
  recompiles; boot 273 tests.
- Boot 272 (`f6e3a49e`, compile boot, green square + bypass): store
  generation 82 from earlier boots; recompiles through the boot
  (18 fixed_frag dumps); no completed scanout read all boot
  (44 pending); user powered off at 1268.338 s. Still black.
- Boot 273 (`f6e3a49e`, cache hit): fullscreen draw at 246.071 s
  (1366x768, busy 22138 us, variant blake3 bd544ba8.., 92 instr,
  trivial 88/112); the only four completed working reads of the
  boot (249.439-252.532 s, surfaces 4/5) are all zero; later probes
  never complete. User powered off at 391.267 s. Still black.
- Finding: `ERROR: send with EOT must use g112-g127` appears in
  boots 272/273 immediately after every small fixed_frag dump
  (4 in 272, 1 in 273) and never after the large scheduler-allocated
  variants. It predates the green square (boots 263/265/270/271).
  Cause: Stela's trivial-first allocation for fixed_frag
  (`assign_regs_trivial`) lays registers out sequentially and never
  pins the EOT send's source to g112-g127 the way the scheduler's
  allocator does (`elk_fs_reg_alloc`). Patch `0108` pins it.
- Build `1c8a2925`: EOT pinning in the trivial allocator, green
  square and constant-green diagnostics unchanged. Boot 274
  recompiles (validator errors must vanish from its dumps);
  boot 275 tests whether the square (or green) reaches the screen.
- Boot 274 (`1c8a2925`, EOT pin): all pipeline-store hits (12+7+2+3+2,
  misses=0, generation 114 unchanged) — the store key does not include
  the ELK binary, so nothing recompiled and the EOT pin was not
  exercised (no dumps, hence also no validator errors). Fullscreen
  draw at 238.807 s; two completed working reads (242.350/243.659 s)
  zero. Still black; last line 299.310 s.
- Boot 275 (`1c8a2925`, cache hit): same, all hits; tile draw at
  228.090 s; two completed reads (242.656/244.781 s) zero; Language
  Chooser at 309.549 s; user powered off at 454.717 s. Still black.
- The pipeline store was renamed aside (`pipeline.bin.pre274-*`)
  and a blank 64 MiB store recreated, forcing full retranslation
  with the EOT pin active. Boot 276 recompiles; boot 277 tests.
- Boot 276 (`1c8a2925`, fresh store, EOT pin): full recompile (10
  fixed_frag dumps, saved generations 1+). EOT validator errors
  persist (6) and dump hashes are identical to boot 272's
  pre-pin binaries (e.g. c3afe0f1..), so the pin did not change
  these allocations; the visible RT send still sources from g14.
  Fullscreen draws at 771.481 s; completed reads (726-731 s and
  851.936 s) zero. User powered off at 1026.127 s. Still black.
- Boot 277 (`1c8a2925`): store read back as empty again
  (`stored=0`), so it recompiled identically (12 dumps, same
  hashes, 8 EOT errors, one `GPU READ refused: OutOfMemory` at
  790.762 s). Fullscreen draws at 537.282/767.609 s; reads at
  726.534/727.670/877.909 s zero. Powered off at 1031.346 s.
- Build `a5e023f9`: whole-shader gradient fallback back on (the
  boot-226 test) on the current bypass loader, plus a one-line
  diagnostic in the trivial allocator reporting why the EOT pin
  does or does not fire. Store reset again (ELK-only changes do
  not invalidate it). Boot 278 should show the gradient from
  ~240 s if the downstream path still works; boot 279 confirms
  from the cache.
- Boot 278 (`a5e023f9`, supposed gradient build): still black, and
  the log proves the gradient never ran — no "gradient fallback
  active", no EOT pin log, real bodies compiled (16608-instr
  variants), hashes identical to boots 272/276/277, EOT errors
  persist, DCP surfaces nonzero=0/256, scanout zero. Last line
  980.715 s, no power-button line captured.
- Root cause found: `cargo xtask dist` was reusing the previous
  stela-mesa build artifacts after Mesa-only changes, so patches
  0108/0109 (and possibly 0107) never reached the EFI even though
  `libstela-nvk.a` contained them (verified by marker strings:
  absent in stela.efi before the forced relink, present after).
  Boots 274-278 therefore never tested the EOT pin or the
  gradient. After any Mesa-only change, delete
  `target/boot/.../build/stela-mesa-*` and `deps/libstela_mesa*`,
  touch the archives, dist, and grep the EFI for a marker string
  from the patch before deploying.
- Build `5674a620`: same sources as `a5e023f9` (gradient on, EOT
  pin + log, green square) but force-relinked; marker strings
  verified in stela.efi. Store reset again (pre278 rename).
  Boot 279 is the first true gradient test on the current loader.
- Boot 279 (`5674a620`, true gradient build): GRADIENT VISIBLE.
  "ELK FS gradient fallback active" at 225.791 s, trivial 13/112,
  EOT pin fired (opcode=90 vgrf=5 size=4 reg=124 seq=13), zero
  EOT validator errors, scanout nonblack=66048/66048 with the
  gradient's bottom-left first pixel, DCP nonzero=255/256,
  presents flowing. The whole downstream path (vertex, raster,
  framebuffer RT, working-image read-back, scanout) works on the
  current bypass loader. User powered off after seeing it
  (last line 369.133 s); no FATAL/OOM.
- Build `a1b594e0`: real shaders back on (gradient off), green
  square early-out with an insertion log, EOT pin retained.
  Force-relinked with marker verification (green-square and pin
  strings present in the EFI, gradient/magenta dead-stripped).
  Store reset again. Boot 280 recompiles the real shaders;
  boot 281 is the test: green square top-left (or constant-green
  textures) from ~240 s if fragments execute at all.
- Boot 280 (`a1b594e0`, real shaders + green square + EOT pin,
  force-relinked): first fixed_frag compile inserted the square
  and pinned EOT (vgrf=14 -> g124, zero validator errors), then
  `STAMBHA FATAL Mesa aborted` at 234.467 s. Cause:
  `fs_nir_emit_jump` marks `nir_jump_return` UNREACHABLE — the
  raw early return aborts the ELK visitor. (This also means the
  green square could never have worked as written; boots 272/273
  must have run a stale binary without it.) User powered off at
  300.787 s, screen black from the ~234 s stop.
- Build `b46b97f2`: `nir_lower_returns` runs right after the
  green-square insertion (patch `0111`); marker strings verified
  in the EFI (v2 square log, pin log; gradient dead-stripped).
  Store reset again. Boot 281 recompiles; boot 282 tests:
  green square top-left from ~240 s if fragments execute.
- Boot 281 (`b46b97f2`, compile boot, lower_returns fix): no abort.
  Green square inserted (222.232 s), EOT pin fired (vgrf=14 ->
  g124), zero validator errors, constant-green diagnostic active.
  Fullscreen draws at 527.972 s; completed working reads at
  516.598/654.479 s zero; DCP nonzero=0/256 throughout. User
  powered off at 716.129 s. Still black.
- Boot 282 (`b46b97f2`, cache hit): fullscreen draw at 244.266 s;
  six completed reads (239-513 s) all zero; DCP zero throughout.
  No FATAL/OOM. Still black.
- With the EOT pin correct, the square inserted, texture reads
  forced green and residency forced, real fragments still output
  nothing, while the whole-shader gradient (no inputs, no
  discard) displays fully (boot 279). Remaining difference:
  discard/kill handling (uses_kill predicates the FB write on
  the f0.1 sample mask) and the varying/payload setup that only
  the real shaders exercise.
- Boot 283 (`b8156b30`, discard strip): strip removed 4 discards
  (241.961 s), square inserted, pin fired, no abort, no EOT
  errors. Fullscreen draws at 771.751 s; reads at 744-851 s zero;
  DCP zero. Still black. Last line 972.778 s.
- Boot 284 (`b8156b30`, cache hit): fullscreen draws at 244.154/
  885.068 s; five completed reads zero; DCP zero throughout;
  one GPU READ OOM refusal at 355.196 s (recovered). Powered off
  at 981.848 s. Still black.
- Small-variant hashes in 283 are identical to 281 despite the
  strip, suggesting the drawing variants' discards were either
  already dead or uses_discard stayed set there (clearing was
  conditional on removals in that compile). Next build: square
  store unconditional (no frag_coord condition) and
  uses_discard=false unconditionally for fixed_frag. If that
  shows green, fragments spawn and the FB write works; the
  blocker is the condition and/or kill mask. If still black,
  fragments never spawn or the write path differs by prog_data.
- Boot 285 (`8b2ff74b`, unconditional square + forced
  uses_discard=false): first fixed_frag compiles succeeded
  (19/21/24-instr dumps, no EOT errors), then host fault
  `vector=14 ... image+0x2f95979` at 257.458 s,
  `STAMBHA STOPPED` 259.713 s (backlight off). No draws, no
  scanout. User powered off at 1459.771 s.
- Boot 286 (`8b2ff74b`, store hits from 285): same fault at
  229.077 s after the first exec, STOPPED 230.595 s,
  backlight off; user powered off at 430.772 s. The first
  compiled variant that boot had no DATA0 output (square not
  inserted) and its hash matched the pre-v4 binary.
- v4 is reverted. Next experiment from the stable v3 baseline
  (boots 283/284, no fault): force the scheduler allocator for
  fixed_frag (trivial_fits=false), keeping the conditional
  square, discard strip and EOT pin. This tests the trivial
  register allocator itself, which Stela added for fixed_frag
  and which skips the scheduler path's flag/EOT handling.
- Boot 287 (`50c77c37`, scheduler allocator, compile boot):
  scheduler path confirmed ("register allocation" log, dumps
  "scheduled with mode top-down"), square inserted, discard
  strip removed 4, zero EOT errors, no abort. Long compiles
  (89 s / 72 s for the big variants). Fullscreen draws at
  547.659/1189.664 s; reads at 552.589/600.439/1233.185 s zero;
  DCP zero throughout. Last line 1381.577 s. Still black.
- Boot 288 (`50c77c37`, cache hit): fullscreen draws at
  275.161 s; reads at 237.530/238.650 s zero; DCP zero.
  Powered off at 571.099 s. Still black.
- The trivial allocator is exonerated. Next diagnostic: an
  unconditional green store at the very end of fixed_frag
  (no frag_coord condition, no early return/lower_returns),
  with uses_discard forced off and the end-store overwriting
  whatever the body wrote. Trivial allocator restored for
  compile speed. If green shows, fragments spawn and FB
  writes work for the real prog_data; if still black, they
  do not.
- Boot 289 (`73380731`, v5 end-store, compile boot): end-store
  inserted, pin fired (vgrf=0 -> g124), discard strip active,
  no fault, zero EOT errors. Several small variants collapse
  to one identical 7-instruction binary (body DCE'd by the
  end-store overwrite); most hashes differ from boot 283, one
  (57-instr 2e8f60b9) is unchanged. Fullscreen draws at
  539.559/709.928 s, but ZERO completed scanout reads all boot
  and DCP nonzero=0/256 at 709.928/769.931 s. Powered off at
  1044.129 s. Still black.
- Boot 290 (`73380731`, cache hit): store hits (end-store
  blobs from 289); fullscreen draws at 244.274/334.508 s;
  completed reads at 244.216/245.323/246.514 s zero, then the
  scanout stall again (no completes after 246 s); DCP zero.
  Storage descriptors exhausted at 250.723 s. Powered off at
  391.797 s. Still black.
- The scanout stall (completions stop after the first burst
  in real-shader boots) confounds screen observation, but
  DCP zero after draws (encode path worked in boot 279) says
  the working image really is zero. Fragments of the real
  prog_data either never spawn or their FB writes never land.
  Next: compare hasvk PS/SF state emission against prog_data
  (inputs, barycentrics, dispatch regs) for real vs gradient.
- Boot 291 (`5b690d98`, progdata dump, compile boot): prog_data
  for the real variants looks sane (varying_inputs 0/1/6,
  dispatch8 only, kill=0 after the strip, depthmode=0,
  barycentric perspective-pixel for the big variants,
  grfstart 2/4/6, colorout bitmask nonzero). Fullscreen draws
  at 540.120/710.341 s; reads at 708.523-716.578 s (surfaces
  12/13) zero. Boot ran to 1490.634 s. Still black.
- Next: log the packed 3DSTATE_PS/WM fields and binding-table
  head entries hasvk actually emits/records for the real
  pipelines, to compare against prog_data (kernel pointers,
  dispatch enables, attribute enable, RT binding entry).
- Boot 292 (`84c4b208`, PS/WM/BT state dump): PSSTATE sane
  (ksp0 offsets 0x28400-0x80000, disp8=1, attr=1, grfstart
  4/6; SamplerCount=0 on all varying pipelines including the
  btcount=115 one), WMSTATE barymode matches progdata,
  BTHEAD captured only btcount=115 draws (RT entry set=255
  idx=0). Fullscreen draws at 555.073 s; reads at
  651.277-1006.463 s zero. Still black. Boot ran to 1487.866 s.
- The end-store may miss the exit block for some variants
  (one 57-instr variant's hash is unchanged across v2/v3/v5;
  that variant also has no DATA0 output). Next build: entry
  unconditional store with lower_returns (v4-style) but with
  uses_discard clearing conditional again (v3-style), plus
  the end-store kept. This isolates whether the v4 host
  fault came from the forced clear or from lower_returns.
- Boot 293 (`6655fe97`, entry unconditional store +
  lower_returns, conditional uses_discard clear, end-store
  kept): entry/end stores inserted, first compiles fine
  (7-instr variants), then host fault `image+0x2f97fa9`
  (same table-lookup pattern as boots 285/286) at 250.901 s,
  STOPPED 252.386 s, backlight off. Powered off at 731.739 s.
- Boot 294 (`6655fe97`, cache hits from 293): same fault at
  225.901 s after the first exec, STOPPED 227.806 s,
  backlight off (user report matches).
- The v4 fault is isolated: it comes from the entry
  unconditional store + nir_lower_returns combination, not
  from forced uses_discard=false (v8 kept that conditional
  and still faults; v3/v5 without entry lower_returns were
  stable). Do not reintroduce lower_returns on these shaders.
- Build `837b73c1`: v8 entry store reverted (stable v5/v3
  diagnostics retained: end-store, discard strip, EOT pin,
  trivial allocator, progdata + PS/WM/BTHEAD logs), plus a
  VUEMAP log (VS->FS vue map slots/valid/input_slots_valid)
  at each fixed_frag compile. Marker-verified in the EFI
  (v9 present, v8 absent). Store reset. Boot 295 (compile,
  ~600 s) captures VUEMAP lines to compare with inputs_read.
- Boot 295 (`837b73c1`, vue map dump, compile boot): stable,
  no fault. VUEMAP: params->vue_map is empty/null for FS
  compiles (upstream hasvk behaviour on Gfx7; SF does the
  mapping), while key->input_slots_valid is correctly rich
  (0x1f00061001 for the big variants, matching inputs_read
  bits 32-36). Fullscreen draws at 527.960/706.656 s, reads
  at 682-688 s zero, encode copies run (copied>0) yet DCP
  nonzero=0/256 — the working image really is zero. Powered
  off at 708.875 s.
- Next: gated batch dump (intel_print_batch for the first
  large submits) to inspect the actual 3DSTATE_PS/SF/CLIP/SBE
  and kernel pointers of a real fullscreen draw.
- Boot 296 (`39a4a940`, gated batch dump): all four gated
  dumps captured (251.721/257.071/513.992/525.041 s) but
  intel_print_batch is the release stub ("Batch logging not
  supported on Release drivers") — the real decoder needs
  expat, which the loader build lacks. No fatal; powered off
  at 832.115 s. Screen black as expected.
- Next: dump raw batch dwords in the gate and decode
  3DSTATE_PS/WM/CLIP/SBE/BINDING_TABLE_POINTERS offline
  against gen70/gen75 xml.
- Boot 297 (`e406609d`, raw batch dump): dump #1 printed the
  full 16 KiB batch (512 dword lines, 247.512-252.255 s) but
  the print blocked the submit path ~5 s and the guest
  panicked (Debugger synch pending; apple-wdt reset at
  254.629 s, RESTART 265.119 s). Boot 298 is the reboot.
  In dump #1, every 3DSTATE_PS block has all-zero payload
  dwords except dw1 (KernelStartPointer); WM/CLIP likewise
  mostly zero. Whether this is pre-patch state at the print
  site or the executed state is unclear.
- Build next: PSPACK dump right after the PS pack at pipeline
  creation (unambiguous), batch dump shrunk to 1x4 KiB to
  avoid the panic.
- Boot 299 (`87b0e112`, PSPACK dump): PSPACK proves the PS
  pack in the pipeline batch is correct at creation
  (dw2 has btcount=2, dw4 has disp8/attr/maxthreads,
  dw5 grfstart=4). The shrunk batch dump (128 lines) still
  blocked the submit path ~1.9 s and the guest panicked
  (Debugger synch pending, WDT reset 261.799 s, RESTART
  272.278 s). Batch printing in the submit path is unsafe
  in this loader and is disabled next build.
- Next: compare pipeline-batch vs cmd-batch PS dwords at
  bind time inside anv_batch_emit_batch (memcpy point).
- Boot 300 (`78adc1fd`, emit-batch compare): src and dst PS
  dwords match exactly at all three sampled binds — the
  pipeline->cmd batch copy is correct. No panic (batch dump
  disabled). Fullscreen draws at 544.771 s; reads at
  592.138-597.817 s zero. Still black. Boot ran to 1329.022 s.
- Next: log the PS dwords after reloc patching in
  relocate_cmd_buffer (one line), to verify the executed
  KernelStartPointer VA.
- Boot 301 (`f00d0b82`, reloc PS dump): RELOCPS never fired —
  relocate_cmd_buffer is not reached (kernel-reloc fallback
  path taken, or the primary batch BO is not in seen_bbos).
  EMITBATCH copies correct again. No panic. Reads at
  524.571-526.645 s zero. Powered off at 683.927 s.
- Next: dump all state blocks (PS/WM/CLIP/SF/SBE/BTP) from the
  cmd batch right after the bind-time copy, once, for the
  btcount=3 fullscreen pipeline; plus STATE_BASE_ADDRESS.
- Boot 302 (`acf53677`, bind-state dump): SBA dwords sane
  (surface base 0x8000000, dynamic 0x4000000, instruction
  0x14000000 — all matching execbuf BO offsets). BINDSTATE
  never fired: its gate shared the EMITBATCH 3-limit, spent
  on early btcount=2 binds at 248 s. Reads at 720-723 s zero
  after fullscreen draws at 766.964 s window; powered off
  at 836.856 s. Still black.
- Fix: decouple the BINDSTATE gate from the EMITBATCH
  counter; scan every bind until the btcount=3 pipeline.
- Boot 303 (`70a665c2`, BINDSTATE gate fix): BINDSTATE fired
  once at 259.535 s for an early small pipeline (SBE
  readlen=1) via a false btcount match; the fullscreen
  btcount=3 pipeline (created 532.320 s) never dumped.
  SBA sane. Reads at 735.319-740.340 s zero after draws.
  Still black. Powered off at 1001.184 s.
- Working theory for the end-store: nir_impl_last_block is
  not the exit block for some spirv_to_nir CF shapes (the
  57-instr variant's hash is unchanged across v2/v3/v5, and
  the big variant's body is not DCE'd by the end-store).
  Next build inserts the store into every successor-less
  block instead, and gates BINDSTATE on ksp0==0x80000.
- Boot 304 (`c012aa16`, block-end stores, compile boot):
  end-store inserted (1 block in first variant), BINDSTATE
  fired once for the big pipeline (SBE dw1=0x01a01820:
  readlen=3, readoff=2, nattr=6, swizzle on — sane), but no
  WM/CLIP/SF/BTP lines from the copy scan. Fullscreen draws
  at 711.215 s; reads at 690.747-694.002 s zero; DCP zero.
  Powered off at 1084.682 s. Still black.
- Boot 305 (`c012aa16`, cache hit): same BINDSTATE SBE line,
  fullscreen draws at 251.852 s, reads at 250.424-311.724 s
  zero, DCP zero. Powered off at 362.093 s. Still black.
- Block-end stores everywhere still produce nothing, so
  either fragments never spawn or FB writes never land for
  the real prog_data. Next: dump the whole pipeline-batch
  copy at bind (all states) for the big pipeline.
- Review round 2 on the split PRs (CodeRabbit, PR #129):
  fixes folded into the Mesa series by autosquash —
  exclusive pool bounds (MAX+1) and terminal window-exhaustion
  propagation in the block-pool allocator (0054), removal of
  the double nir_instr_remove after nir_def_replace (0070),
  sends-only dump mode plumbed through the generator so
  ordinary dumps stay complete (0105), and the ln+2 packet
  length bias in the bind-state dump (0125). Series rebased
  cleanly (two manual stops); dist build passes.
- Review round 2 on split PR #131 (CodeRabbit, 16 findings):
  - EFI-swap snippet: set -e + test -s before removing the loader
  - bundle_repair: optional-step timeouts now skip instead of
    failing the driver; step tests follow the diagnostics-first
    order (300 s bound).
  - plain --single-user keeps running the repair driver, so it
    is withheld the battery like --bundle-repair; the doc and
    the options/laptop tests state that contract.
  - exported.c mmap_fault uses vmf->pgoff directly (the offset
    was applied twice).
  - boot_bundle: the __DATA offset fallback is now inside the
    BootKC branch only (AuxKC/SPTM/TXM untouched).
  - restore: new Session::restart_preserving_ledger keeps the
    caller's ledger cursor across the stale-stream restart.
  - scanout: fixed-rate sinks accept their current rate;
    direct_base requires premultiplied; transfer_dcp collects
    a finished compose before servicing the link.
  - Resources.m returns nil instead of a copied snapshot when
    the import fails.
  - llvm.sparse re-includes llvm/lib/Target/X86/** for
    library_units.
  - xtask: ensure_libdrm_link before the cached-config return;
    selection tests set STELA_VULKAN_INTEL/AMD explicitly; the
    anv requirements test counts substituted() entries.
  - Split fix: xtask/src/gpu/radv/metal.rs uses the driver API
    added by split 2, so it moved there; split 3 now compiles
    standalone (cargo check -p xtask and its crates pass).
    Sizes: 100 / 95 / 49 files, disjoint and covering the whole
    haswell-wip diff exactly.
- Review round on split PR #130 (CodeRabbit, 16 findings):
  - nvk gating completed in the boot display: the GopScanout GPU
    field, probe counters and every GPU display call sit behind
    `feature = "nvk"`, as do the stray references in gpu.rs,
    interrupts.rs and start.rs; the default-feature (empty)
    UEFI check passes with no warnings and the CPU scanout is
    the path taken there.
  - Relight restores the brightness `follow_brightness` selected
    (shared level, maximum before any key), and every
    display-off/lid-off path cancels a queued relight, so an off
    request can no longer be undone by the next GPU pump.
  - `job_parked` tests whether a parked key still waits, not
    merely whether its record remains; `driver_message` no
    longer flushes the log inside `without_yields`.
  - `attach_input` (stela-soc) keeps the input port connected
    when the keyboard carries System Control, so lid sleep
    still reaches the guest with `--no-guest-hid`.
  - host.c computes JIT protection bits independently:
    read-only data under MF_READ now stays read-only, RW/RX/RWX
    unchanged.
  - `park_on_lock` re-reads the lock word after MONITOR and
    only then MWAITs, closing the missed-release window.
  - The native scanout composition buffer is charged to the
    device allocation total and released for the same bytes.
  - Conversion tests follow whole-plane stores for storing
    passes (decode only when the planes changed); the
    read-back test uses the 16-byte working texel, and unified
    rendered surfaces keep their device copy as intended.
  - The descriptor heap layout/pool take update-after-bind and
    partially-bound flags only when the device enables the
    matching features; `memory_address`/`address` no longer
    query buffer device addresses without the feature.
  - Display turns drain retired read-backs, and `open_from`
    failure collection shares the effective `bound_draws`
    predicate (including the software fallback).
  - The LLVM MCJIT object dump walks sections from `e_shoff`
    with `e_shentsize` stride, bounded by `e_shnum` and the
    object size behind a 64-byte minimum guard.
  - Skipped deliberately: the bottom-layer alpha override
    (e3cb78106) stays — removing it re-blacks the desktop on
    the Haswell display path until that path itself is fixed.
  Validation: stela-driver-gpu `metal` check, extended_planes
  tests (11 passed), stela-soc machine tests, the
  default-feature boot check, and `cargo xtask dist`.
- Re-review on #130 (5 findings):
  - A refused backlight power-on in the relight path is logged
    in its own line instead of being discarded before the
    level re-apply reads as full success.
  - Without `PARTIALLY_BOUND` the heap arrays are filled with
    their null descriptors at layout creation (Haswell's small
    arrays included), so no statically used slot is invalid.
  - Without the update-after-bind features, `write_descriptor`
    waits for submissions in flight to finish before rewriting
    the one heap set, instead of updating it under them.
  - `job_stall` selects the oldest parked record whose job
    still waits, and takes ticks, slices and the running flag
    from that job (active or set aside), zero while queued.
