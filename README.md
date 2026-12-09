<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/canvas-night.svg"><img src="assets/readme/canvas-dawn.svg" width="100%" alt="Stambha: Apple-silicon macOS, on the PC you already have. It runs the real, unmodified Apple-silicon macOS on an ordinary Intel or AMD PC, translating it as it runs. Status: NVIDIA works; AMD and Intel experimental; macOS's own Wi-Fi menu works on RTL8852CE, Intel AX201 and AX211, and MediaTek MT7922; laptops partly; sound and Bluetooth new. Speed: Stambha 0.6 is about 1.5x Stela 0.5.0; V2 is being rebuilt for speed."></picture></p>
<p align="center"><a href="https://github.com/garvitsurana271/stambha/releases/latest"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-download-night.svg"><img src="assets/readme/btn-download-dawn.svg" width="32%" alt="Download Stambha 0.6.5"></picture></a>&nbsp;<a href="https://discord.gg/M66z9fPJy5"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-discord-night.svg"><img src="assets/readme/btn-discord-dawn.svg" width="32%" alt="Join the Discord"></picture></a>&nbsp;<a href="https://garvitsurana271.github.io/stambha/"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-website-night.svg"><img src="assets/readme/btn-website-dawn.svg" width="32%" alt="Website"></picture></a></p>
<p align="center"><sub>Stambha runs the real, unmodified Apple-silicon macOS on ordinary Intel and AMD PCs, desktops and laptops, from a USB stick. Free and open source.</sub></p>

<!-- SCREENSHOTS: add community showcase shots here once their owners say yes, each with "by @name" under it -->

## The details

| | What it means |
|---|---|
| 🖥️ **macOS on your PC** | Apple-silicon macOS boots, with NVIDIA GPU acceleration (GTX 16, RTX 20/30/40/50) |
| ⚡ **About 1.5x faster than Stela 0.5.0** | Hundreds of translator and engine improvements, and Apple's matrix engine (AMX) running natively on your CPU |
| 🛡️ **Steady** | No Wi-Fi freezes, laptop touchpads stay working, and a macOS crash stops cleanly with the log saved |
| 📶 **macOS's own Wi-Fi menu** | Click the Wi-Fi icon, pick your network, type the password. Works on Realtek RTL8852CE, Intel AX201 and AX211, and MediaTek MT7922 (AMD RZ616). Experimental on Intel AX200/AX210/BE201, MediaTek MT7921/MT7925/MT7902 and Realtek RTL8822CE |
| 🔊 **Sound and Bluetooth** | macOS plays through your PC's speakers or headphone jack, and pairs mice, keyboards, headphones and phones. Microphones don't work yet |
| 💻 **Laptops** | Touchpad, battery, lid and brightness keys are on by default. Real sleep isn't here yet |
| 🎮 **AMD & Intel graphics** | Experimental, in the same download: Radeon RX 6000 and RX 7000 cards boot macOS, and Intel Iris Xe and UHD built-in graphics reach the macOS desktop (RX 9000 in testing; early builds on Discord) |

## Safe for the system you already have

Installing macOS next to Windows or Linux should never risk them. Stambha's installer:

- uses **only unallocated space**: it never resizes, moves or deletes a partition;
- checks the partition table it's about to write against **both** GPT copies, and refuses an unexpected layout;
- **reads back every write** before making the next one;
- offers **Check only**: a full dry run of the install plan that writes nothing at all.

> [!WARNING]
> Experimental. It may not boot on your hardware, and it's slower than a real Mac. Back up anything you care about.

## Get started

1. **[Download Stambha](https://github.com/garvitsurana271/stambha/releases/latest)** for Windows or Linux. One download
   covers NVIDIA, AMD and Intel graphics; test builds are on Discord.
2. **Make the USB stick:** run `stambha create` and pick your stick. Already on Stela? `stambha update` keeps your macOS.
3. **Boot from the stick** and choose **Install macOS**. It installs into empty space next to your other systems.

Stuck? **[Join the Discord](https://discord.gg/M66z9fPJy5)**: help, hardware reports and early builds live there.

<details>
<summary><b>Requirements</b></summary>
<br>

| Part | Requirement |
|---|---|
| CPU | Intel or AMD x86-64-v2 or newer (Intel Nehalem, AMD Bulldozer). AVX2 and AVX-512 are used when present. |
| Memory | 8 GB or more with a graphics card (16 GB recommended). Built-in graphics borrow part of the RAM, so use 12 GB or more |
| Firmware | 64-bit UEFI with Secure Boot off |
| GPU | NVIDIA GeForce GTX 16 or RTX 20/30/40/50 series. Laptops with a MUX switch: use dGPU-only mode. AMD and Intel: experimental |
| Disk | NVMe, or SATA in AHCI mode, with **60 GB or more of unallocated space** (shrink a partition, leave the space empty) |
| Network | Ethernet (Intel, Realtek, Broadcom, Aquantia, Qualcomm Atheros, common USB adapters) or Wi-Fi: Realtek RTL8852CE works, the other cards listed above should work. To install over Wi-Fi, pick a network in the boot menu first. Broadcom and Realtek RTL8852BE Wi-Fi: no driver yet |
| USB stick | 8 GB or more |

</details>

<details>
<summary><b>Build from source</b></summary>
<br>

```sh
git clone https://github.com/garvitsurana271/stambha
cd stambha
cargo xtask dist
```

You need [Rust](https://rustup.rs), git, Python 3.10 or newer, and LLVM 21-23 with Clang, LLD and libclang. The first
build fetches and compiles Linux, Mesa and LLVM sources and takes a long time. It writes `target/release/stela`: the
command keeps its original name until the rename to `stambha` lands.
</details>

## What's next

- **0.6.5 (out now):** macOS's own Wi-Fi menu, Bluetooth, sound, laptop battery and brightness keys, a smoother pointer,
  and many fixes from your logs ([full changelog](https://github.com/garvitsurana271/stambha/releases/tag/v0.6.5))
- **The next big release:** big speed work, real sleep, and an installer app with a hardware check

## Contributing

Pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). Testing on your hardware and posting a hardware
report helps just as much. Questions: the **#faq** channel on [Discord](https://discord.gg/M66z9fPJy5). Bugs:
[open an issue](https://github.com/garvitsurana271/stambha/issues/new/choose).

<a href="https://github.com/garvitsurana271/stambha/graphs/contributors"><img src="https://contrib.rocks/image?repo=garvitsurana271/stambha" alt="Contributors"></a>

## Credits

- Stambha is built on [Stela](https://github.com/tylertms/Stela) by **Tyler Smith** (tylertms): the translator, the
  Metal driver and the Apple-silicon hardware model come from his work. Thank you, Tyler.
- The Wi-Fi driver is a Rust port of Linux's `rtw89` by Realtek and the Linux wireless developers.
- Mesa, Linux and LLVM: see [NOTICE](NOTICE).
- Code from [rqffael](https://github.com/rqffael), [Cheering19](https://github.com/Cheering19), [MGKFN](https://github.com/MGKFN),
  [BluePhi09](https://github.com/BluePhi09), [MiniSkoot32](https://github.com/MiniSkoot32) (the `stambha readme`, `license` and `notice`
  commands), [gqm321](https://github.com/gqm321), [meuhland](https://github.com/meuhland), [G-Nug85](https://github.com/G-Nug85),
  Android-Artisan, [justpainful](https://github.com/justpainful) and [CiccioBro17](https://github.com/CiccioBro17).
- Everyone who tests and sends a log.

Maintained by **Garvit Surana** ([@garvitsurana271](https://github.com/garvitsurana271)).

## Legal

Stambha contains no Apple software. You are responsible for following Apple's software license agreement and terms of
use. Stambha's code is GPL-2.0-or-later; files whose SPDX line says otherwise keep their own terms. The boot program
contains Linux code and is distributed as a whole under GPL-2.0-only; [NOTICE](NOTICE) gives the terms for each program.
See [LICENSE](LICENSE).

<p align="center"><sub>स्तम्भ (stambha): "pillar", as in the Ashoka pillars.</sub></p>

### Iteration note (8b66af3bd) — AMD Polaris 11 command-line words

The AMD GPU claim now fills the Polaris 11 part's command-line words (`amdgpu.runpm=0 amdgpu.dc=1`) from the recipe's family name, where before it left `parameters` empty. The words name the two settings the 2016 MacBook Pro 15" needs turned off and on there; the recipe exposes them by the family name (`POLARIS11`), and the claim passes them to the GPU's Linux environment instead of leaving them out. Verified with uefi `cargo check` and `cargo clippy -D warnings` for the boot crate with the `amdgpu` feature, plus `cargo check -p stela-loader --features amdgpu-port`; the working tree is clean.

### Iteration note (6fdb1f99d, 356d79702) — boot log trace lines for the host-firmware read and the bundle search

The host-firmware read now stores each of its subphases to the USB as it runs (smbios, wifi, manifest, bundle, catalog), and the bundle search stores each volume it names before reading it (boot volume first, then each other volume in turn). Each line is flushed before the phase's work starts, so a stall leaves the last stored phase or volume on the stick — the last line names where the read stopped. Verified with uefi `cargo check` and `cargo clippy -D warnings`; the working tree is clean.

### Iteration note (0ec956eae) — USB added line names each device by its summary

The USB added line now names each new device by its full summary — location, speed, IDs, product and each interface's class, subclass and protocol — where it named only the location, so a USB device Stela did not take can be told apart on the stick. Verified with uefi `cargo check` and `cargo clippy -D warnings`; the working tree is clean.

### Iteration note (42210e145) — input device negotiation and silent HID report logging

Each host input device now logs the negotiation it read at start, and a HID interface that gives no input logs up to four distinct reports as they arrived, each once (a boot shows what its endpoint actually carries where the cursor never moved). Verified with uefi `cargo check` and `cargo clippy -D warnings`; the working tree is clean.

### Iteration note (3f7963df5) — AMD test targets include polaris11

The AMD image, copy and resource tests exercise `polaris11` beside the other GFX targets, the RADV device test probes the robustness2 and maintenance5 feature structures the Metal backend's chain needs, and surface.c follows the same target list. Verified with `cargo test -p stela-driver-gpu --lib` (73 passed); the working tree is clean.

### Iteration note (b81beaf8d) — libc test reads ANV's CCS state as the boot leaves it

The libc test reads ANV's CCS state as the boot leaves it — CCS on by default, no `INTEL_DEBUG=noccs` unless the boot turns it off — matching the driver's default. Verified with `cargo test -p stela-driver-gpu --lib`; the working tree is clean.

### Iteration note (daa15b73b) — Polaris 11 firmware files pinned in the amdgpu recipe table

The amdgpu recipe table now holds the 19 Polaris 11 firmware files the board GPU loads (CE, MC, ME, MEC, PFP, RLC, SDMA, SMC and their variants) at the pins linux-firmware carries. The left-out test reads POLARIS11 as driven by the early Apple family list, the bundle counts follow (367 files, 65 MB), and the CLI's default features leave the AMD port out of every stick as the Intel-only boot image holds. Verified with `cargo test -p stela-loader --features amdgpu-port` (400 passed) and `cargo clippy -D warnings`; the working tree is clean.

### Iteration note (8825a72d1) — AMD IVMR test resolves a dGPU's unit and VRAM scope

The AMD IVMR test resolves a discrete GPU's IOMMU unit and its per-device VRAM scope to one requester in every block order, so a dGPU behind a root port reads the same requester whichever order the tables come in. Verified with `cargo test -p stela-driver-base --lib bus::dma::amd::ivrs` (13 passed); the working tree is clean.

### Iteration note (9fe24913b) — cargo fmt --all

`cargo fmt --all` over the LPSS SPI driver, the input device's SPI arm, the probe's SPI claim and the check lane's feature lists, so the tree's formatting matches what cargo fmt writes (the check lane's `cargo fmt --check` step had been failing on these). Verified with `cargo check -p stela-drivers` and `cargo test -p stela-drivers --lib` (1836 passed); the working tree is clean.

### Iteration note (aaad6d4ac) — cargo fmt over the boot crate

`cargo fmt --manifest-path crates/stela-boot/Cargo.toml` over the settings resolve's ready line, so the tree's formatting matches what cargo fmt writes for the boot crate's manifest (the check lane's per-manifest `cargo fmt --check` step had been failing on it). Verified with uefi `cargo check` and `cargo clippy -D warnings`; the working tree is clean. Also freed ~1.6 GB of stale build artifacts (4 xtask test binaries and the host-target incremental cache) after the disk hit 100%.

### Iteration note (97f42ee17) — ANV keeps CCS on by default

ANV keeps Gen12's CCS aux compression on by default (the counterpart of RADV's nodcc), where the boot runs it with `INTEL_DEBUG=noccs` only when asked to turn it off (`--no-intel-ccs`). The libc test's host stub (`stela_libc_intel_ccs`) answers the boot's default (on), so the C library's test reads ANV's CCS state as the boot leaves it — fixing the `!getenv("INTEL_DEBUG")` check that failed during `cargo xtask dist`. Verified with `cargo test -p stela-driver-gpu --lib` (73 passed).

### Iteration note (54e73892b) — disk serial search stores each read

The disk serial search (`whole_disks` → `disk_serial`) now stores each of its reads to the USB before it is issued — NVMe identify, disk info, ATA pass-through, USB serial, card serial — so a boot that stops in the search leaves the read it stopped in on the stick, as the disk walk does. The search's lines name the bus and the read. Verified with uefi `cargo check` and `cargo clippy -D warnings`; the working tree is clean.

### Iteration note (boot image built) — the dist image carries the new diagnostics

`cargo xtask dist` now builds cleanly: the boot image (`stela-dist.efi`) and the CLI (`stambha`) carry the disk-walk, disk-serial-search, GPU-claim, host-firmware and bundle-search trace lines, the AMD Polaris 11 firmware files and command-line words, and ANV's CCS-on default. The libc test's `!getenv("INTEL_DEBUG")` check passes (ANV keeps CCS on by default). The image is ready to boot; the `apple_set_os` GPU switch takes effect at the next start, and the new trace lines show where the disk walk or serial search stops.
