# Resume notes

Where the work stands, for a new session. The repository and the pushed
branches carry the changes; this only names them.

## Tree

- Branch `haswell-wip`, latest commit `ed78716fa`, pushed to
  `dinosauria123/stambha`.
- Patches `third_party/patches/mesa/0141`..`0149` are the Mesa-side record of
  this session's work; the Mesa submodule's working tree holds them.
- Reference trees, kept apart from this one: `/home/dino/stambha-0.6.7-beta2`
  and `/home/dino/stambha-0.6.7-beta3` (clones of the public tags).

## Done in the last session

- Compile time of the huge fixed-fragment shader: 131-168 s to 36-85 s
  (register allocation alone 102-119 s to 9-27 s), by batched spilling, a
  sweep for the live-range interference, one scan for the spill choices, an
  adjacency bitset bounded past 16384 nodes, a NIR iteration cap and
  optimization trims for the huge shader.
- Two job slices run at once (one of the queue's, one set aside) on stacks of
  their own.
- A submission the kernel driver never took is sent again rather than losing
  the device (from 0.6.7-beta.2).
- The boot's NIR cache keeps 64 MiB; a kernel upload whose state pool has no
  room fails instead of faulting the host.
- CodeRabbit findings on PR 3 fixed: #1 version aliases, #2 half rounding,
  #3 descriptor-null retry, #4 withdrawn allocation record, #5 import
  DEVICE_ADDRESS flag, #6 address probe binding, #7 extended-range backing
  layouts, #8 device loss announced once, and the compile stack kept until
  its job is stored again.
- #10: the Gen7 context workaround write of `CACHE_MODE_0_GEN7` clears
  `RC_OP_FLUSH_ENABLE` in the rmw's value as well as its mask
  (`third_party/patches/linux/0246-gen7-ctx-wa-masked.patch`), where the
  lower half kept the bit the hardware then set.
- The default-context record is skipped only on Gen7, whose context
  workarounds 0246 writes itself (`third_party/patches/linux/0247-gen7-ctx-wa-only.patch`):
  other generations record their defaults and context workarounds as usual.
- The second review of PR 3: a kernel's table address is required only
  when its function reads the table; mesh shaders are not claimed without
  the extension, though the family shim still admits the family; the
  argument-use walk has a work budget; a null-write failure is noted, not
  answered as a completion failure the platform marks as a device loss;
  air_to_nir's unused sampled attachment binding is gone; an explicit
  linear pitch is refused without DRM format modifiers, the plane falling
  back to its aligned copy; lanes are reserved under the jobs lock that
  selects them; and the metal-vulkan build (xtask) compiles.
- The Mesa patch series replays from its pin again: 0141 is regenerated as
  a standalone patch (it was an increment over the one the submodule
  history had applied) and 0150 records the working-tree changes the series
  lacked; all 150 patches applied in order reproduce the working tree.
- The third review of PR 3: a request's DEVICE_ADDRESS flag is kept only
  where the device enables it, a lowered half ALU result keeps its original
  width, a read-write texture's read falls back to its storage image, and a
  set-aside job keeps its running status and age while it executes.
- The fourth review: the lazy argument walk no longer counts a discarded
  call result as a read, a read-back's taken refusal survives a failed
  answer, and the block pool rechecks its growth failure after reserving
  (0146 regenerated); its other findings were already fixed here.
- The fifth review: a refused display read-back is answered as refused
  (and dropped by the boot), not as complete; the display takes a working
  image only from a completed generation (`dd3c030c0`); its other findings
  were not reproducible or need a second count the ResourceId has no field
  for (replied on the PR).
- The sixth review: a maintenance look at a pending pipeline is no longer
  counted as a skipped draw (`850745eda`); the read-write texture fetch it
  flagged is already never CSE-merged (Mesa patch 0129 skips txf/txf_ms and
  drops the set at barriers), and a stage table is addressed through
  hasvk's softpin buffer addresses (0133 exposes `bufferDeviceAddress` with
  softpin), so the `BUFFER_ADDRESSES` substitute only covers the
  requirement check.
- A refused suffix no longer suppresses the submitted prefix's completed
  encodes (`4b25330ad`): each encode names its segment, merged segments keep
  the mapping, and publication takes those below the segments submitted.
- PR 4's review (`461edf08f`): pixel samples and DCP words print only under
  their traces, a failed JIT protection replacement invalidates its cached
  leaves, a canceled relight keeps its power-off obligation until it
  succeeds, a console line after a gap is marked as not continuing it, the
  software stack names keeps_picture, the restore waits on the clock alone
  where it has one and keeps its budget across detaches, the JIT applies
  the requested permissions, NVK writes its incomplete marker first, and
  the software import reads the outside's address flag.
- PR 4's next review (`d4af0a89f`, after the split heads were rebuilt):
  the DCP surface record is a seqlock; a compensation waiting on its retry
  is neither retried early nor left without a scheduled wake; the changes
  notes name `cargo xtask gpu fetch` before a direct `gpu nvk`; the USB
  write target is checked before the build; and Mesa's long-branch
  lowering keeps its structured IF for a non-uniform condition (0150
  regenerated). The Linux series was replayed from its pin and reproduces
  the working tree exactly. The split PRs are stacked slices of one
  branch, so a finding naming an API of a sibling PR is answered as such.
- The local CodeRabbit CLI review of haswell-wip (17 findings): the mesh
  support flag keeps the compiler check; a kernel that reads its table is
  refused without a buffer device address whether or not it is bound; the
  JIT protection validity is tracked per page; exported RAM faults take the
  vma's own (write-back) protection; the software JIT resolves
  memset/memcpy/memmove; each submission's segments carry their own order,
  so a held suffix's encode is not rejected as older, and an asynchronously
  refused submission publishes no encode from its own order on; a
  read-write texture's read keeps an image-load path where no sampled view
  is bound; the native pitch refusal is `Unsupported`, so the aligned-copy
  fallback runs; a timed-out optional repair step is interrupted and waits
  for the shell's prompt; a presenting read takes only the bottom layer's
  surface of a simple offer; and Mesa 0146 wakes waiters on the
  post-reservation failure while 0150 checks uniform load offsets, counts
  the else body, and refuses a lowering under divergent control flow.
  LLVM's X86 pass registration skips a registry that already holds the
  pass instead of registering it twice. Its 14 unverified notes were read,
  not acted on. The boot check of these changes passes
  (x86_64-unknown-uefi, nvk, amdgpu and intel); the GPU crate's tests pass
  (848 and the 3 known `aligned_copies` failures).

## Open

- The local review's remaining findings, from its second run on the fixes:
  a fragment function reading sample counts can pass the table check
  without a usable table; the symbol-free `gIOKitDebug` fallback can clear
  an unrelated field (see below); Apple8/Apple9 family answers; and the
  staged read-back's overlays. Its 14 unverified notes were read. Since,
  its heap, queue, read-back, display, Mesa (0146, 0150, 0054, 0064) and
  Linux (0235, 0238) findings were fixed in the batches above.
  - Sample counts: the check is moot while hasvk exposes buffer addresses
    with softpin (0133); a real fix records sample-metadata reads in the
    reflection (a new field in metal_compiler.h, its ffi mirror, and
    `Interface`) and refuses them in `require_table_address`.
  - Apple8/Apple9: the device does support query texture LOD (the compiler
    advertises QUERY_LOD), so the Apple8 answer is not reporting a missing
    feature; the family shim stays as documented.
  - The staged read-back's overlays: `simple_offer` admits a full-frame
    bottom layer with a cursor above it, and the decoded bottom replaces
    every row the CPU composed with both. A fix could keep each overlay's
    destination rectangle with the offer and skip the read-back's rows
    there (the CPU rows hold the overlays), or keep a separate base image
    and recompose the layers over it. A pending read also needs a persistent
    invalidation when a BGRA or surface-less frame supersedes it, without
    tripping ordinary triple-buffer rotation; and the kept pixels should be
    tied to the bottom surface they represent, which rotation complicates.
- 0154 (one NIR optimization iteration past 32k instructions) is unmeasured:
  it needs a boot that compiles the fixed-fragment shader. A host-side ELK
  benchmark was attempted by linking the GPU build's archives, but the
  mixed Stela-runtime/host ABI crashed it; the clean path is a Mesa gtest
  target in the GPU build (with tests enabled), a larger change.
- `large_blocks`' fatal report can mix a reused allocation's byte count
  with a new site: a generation stamp around the record would fix it.
- The stored generations have no per-segment attribution: an abandoned held
  suffix still publishes its completed generation. The encodes' segment
  records could be extended to them.
- Mesa 0147's two `RND_MODE` instructions should force write-mask-all, or an
  asserting build fails; it needs a Mesa rebuild to check.
- Linux 0235's PPS guard should apply only to the sequencer state inherited
  before Stela's first write: a flag taken from the probe's first look would
  separate it from a normal power-down, which needs hardware to verify.
- `boot_bundle`'s fixed-offset `gIOKitDebug` fallback is guarded by the
  value, not an image identity: a UUID table per admitted build would let it
  gate, at the cost of skipping the patch on every build not in it.
- The guest IORegistry dump worker outlives a `kextunload`: its kext is
  built on the Mac, and a refusal needs the matching `runtime.cpp` change
  tested there.
- The staged read-back replaces rows that held overlays with the bottom
  layer alone, and a later fill composes over the old ones: the GPU base
  should be kept and the current overlays composed before publishing.
- #9 is judged addressed: the Gen7 context workarounds are implemented by
  0246.
- PR 3's drawer-ranking finding is unchanged: `GpuStack::draws()` tells that
  the stack's Vulkan entry is linked, not that it opens the adapter (ANV
  opens Gen9+, hasvk the older GPUs), and the ranking that picks a drawer
  runs before the open. A wrong ranking is reported and falls back to
  lavapipe where it is linked, so it wants a per-adapter selection carried
  into startup and recovery, not a one-line change.
- Its unverified findings were not changed: the 0235 PPS wait's breadth,
  the 0146 pool failure recheck, and the air_texture sampled fetch after a
  fence each need the pinned Mesa or the hardware's behavior checked first.
- The macOS UI still does not appear: the guest draws almost no UI content
  (the display, varying and overwrite paths are ruled out), and WindowServer
  restarts. The last evidence: `SCANOUT GRID` empty but for the cursor.
- IMPORTANT: the GPU device loss on a transfer-only command buffer recurred:
  boot 23 (1697.6 s, command buffer 5153) and boot 37 (583.5 s, command
  buffer 976) each lost the device with no pipeline bound while WindowServer
  held the connection (`GPU FAULT 1/3`, 0 Xid in both). Boot 37 keeps the
  context: `Resetting rcs0 for stopped heartbeat` -> `context reset due to
  GPU hang` -> execbuf2 EIO -> `VK_ERROR_DEVICE_LOST` -> WindowServer's
  connection closed; boot 23's 64 KiB record starts at the fault, so nothing
  before it is kept. WindowServer kept running afterwards in both boots, and
  neither log ends with a stop record. The GPU heap peaked at ~1.6 GB of
  3.8 GB, so this is not an out-of-memory refusal.

## Build

```sh
export PATH="$HOME/.cargo/bin:$PATH"
export STELA_VULKAN_AMD=1 STELA_VULKAN_INTEL_HASVK=1

# After a Mesa change (also writes target/gpu/nvk's archives):
cargo xtask gpu nvk

# Then the image:
cargo build --locked --release \
  --manifest-path crates/stela-boot/Cargo.toml \
  --target x86_64-unknown-uefi --target-dir target/boot \
  --features nvk,amdgpu,intel

llvm-objcopy-20 --strip-debug \
  target/boot/x86_64-unknown-uefi/release/stela.efi BOOTX64.EFI
```

Write `BOOTX64.EFI` to the stick's `EFI/EFI/BOOT/` (or `EFI/BOOT/`), set
`setup.json`'s `stela_version` to the first 16 hex digits of its SHA-256 and
`stela_release` to `0.6.6`, validate the JSON, `sync`, and unmount.

Gates: `cargo fmt --manifest-path crates/stela-boot/Cargo.toml -- --check`
and `cargo test -p stela-driver-gpu --locked --features metal --lib`
(832 tests; `aligned_copies` fails already on this host).

## Pull requests

- Fork `dinosauria123/stambha`: drafts #2, #3, #4 (haswell-split-1/2/3;
  100, 100 and 94 files), slices of `haswell-wip` by file.
- Upstream `garvitsurana271/stambha`: #129, #130, #131 from the same
  branches; their CI runs there (`pull_request`) on every push.
- The fork's `main` follows upstream; the old one is `main-0.6.6-fork`.
- CodeRabbit reviews in English (`.coderabbit.yaml` on the fork's `main`).
  The split heads are rebuilt from `haswell-wip` and force-pushed before a
  review round, so its threads can verify the fixes; a whole branch review
  runs locally with the CodeRabbit CLI (`coderabbit review --agent`).
- From the next changes on: submit them as **stacked PRs** based on the
  split branch that holds the touched files (never all on `main`, which
  would duplicate files across PRs), each under 100 files. The existing
  #2/#3/#4 stay as they are.
