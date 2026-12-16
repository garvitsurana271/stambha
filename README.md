<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/canvas-night.svg"><img src="assets/readme/canvas-dawn.svg" width="100%" alt="Stambha: Apple-silicon macOS, on the PC you already have. It runs the real, unmodified Apple-silicon macOS on an ordinary Intel or AMD PC, translating it as it runs. Status: NVIDIA works; AMD and Intel experimental; macOS's own Wi-Fi menu works on RTL8852CE, Intel AX201 and AX211; laptops partly; sound and Bluetooth new. Speed: Stambha 0.6 is about 1.5x Stela 0.5.0; V2 is being rebuilt for speed."></picture></p>
<p align="center"><a href="https://github.com/garvitsurana271/stambha/releases/latest"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-download-night.svg"><img src="assets/readme/btn-download-dawn.svg" width="32%" alt="Download Stambha 0.6.6"></picture></a>&nbsp;<a href="https://discord.gg/M66z9fPJy5"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-discord-night.svg"><img src="assets/readme/btn-discord-dawn.svg" width="32%" alt="Join the Discord"></picture></a>&nbsp;<a href="https://garvitsurana271.github.io/stambha/"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-website-night.svg"><img src="assets/readme/btn-website-dawn.svg" width="32%" alt="Website"></picture></a></p>
<p align="center"><sub>Stambha runs the real, unmodified Apple-silicon macOS on ordinary Intel and AMD PCs, desktops and laptops, from a USB stick. Free and open source.</sub></p>

<!-- SCREENSHOTS: add community showcase shots here once their owners say yes, each with "by @name" under it -->

## The details

| | What it means |
|---|---|
| 🖥️ **macOS on your PC** | Apple-silicon macOS boots, with NVIDIA GPU acceleration (GTX 16, RTX 20/30/40/50) |
| ⚡ **About 1.5x faster than Stela 0.5.0** | Hundreds of translator and engine improvements, and Apple's matrix engine (AMX) running natively on your CPU |
| 🛡️ **Steady** | No Wi-Fi freezes, laptop touchpads stay working, and a macOS crash stops cleanly with the log saved |
| 📶 **macOS's own Wi-Fi menu** | Click the Wi-Fi icon, pick your network, type the password. Works on Realtek RTL8852CE, Intel AX201 and AX211, and MediaTek MT7922 (AMD RZ616). Experimental on Intel AX200/AX210/BE201, MediaTek MT7920/MT7921/MT7925/MT7902, Realtek RTL8822CE/RTL8821CE/RTL8852BE and Broadcom BCM4350 (Dell DW1820A, WPA2 only) |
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

**New here? Follow the [install guide](https://garvitsurana271.github.io/stambha/guide/)**: it checks your PC and walks you through every step.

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
| Network | Ethernet (Intel, Realtek, Broadcom, Aquantia, Qualcomm Atheros, common USB adapters) or Wi-Fi: Realtek RTL8852CE works, the other cards listed above should work. To install over Wi-Fi, pick a network in the boot menu first. Broadcom Wi-Fi: only the BCM4350 (DW1820A, 14e4:43a3), experimental and WPA2 only. No cable or Wi-Fi? Plug in an Android phone and turn on USB tethering before you start the PC (experimental, not yet tested on real phones). iPhone USB tethering: experimental, on by default: the iPhone must already trust this PC and have Personal Hotspot on before you start the PC; `--no-iphone-tethering` turns it off |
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
build fetches and compiles Linux, Mesa and LLVM sources and takes a long time. It builds `target/release/stambha` on
Linux and `target/release/stambha.exe` on Windows.
</details>

## What's next

- **0.6.6 (out now):** experimental support for 8 GB PCs with built-in graphics, more Wi-Fi cards (RTL8852BE, MT7920,
  BCM4350, RTL8821CE), internet from your phone over USB, and fixes for many more PCs
  ([full changelog](https://github.com/garvitsurana271/stambha/releases/tag/v0.6.6))
- **The next big release:** big speed work, real sleep, and an installer app with a hardware check

## Contributing

Pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). Testing on your hardware and posting a hardware
report helps just as much. Questions: the **#faq** channel on [Discord](https://discord.gg/M66z9fPJy5). Bugs:
[open an issue](https://github.com/garvitsurana271/stambha/issues/new/choose).

<a href="https://github.com/garvitsurana271/stambha/graphs/contributors"><img src="https://contrib.rocks/image?repo=garvitsurana271/stambha" alt="Contributors"></a>

## Credits

- Stambha is built on [Stela](https://github.com/tylertms/Stela) by **Tyler Smith** (tylertms): the translator, the
  Metal driver and the Apple-silicon hardware model come from his work. Thank you, Tyler.
- The Wi-Fi driver is a Rust port of Linux's `rtw89` by Realtek and the Linux wireless developers; the experimental
  Broadcom BCM4350 driver ports Linux's `brcmfmac` (Broadcom Corporation, ISC licence).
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

## bug6: restored the probe's LPSS command-register test and fixed a misspelled name

Copied the `../stambha` tree's newest probe changes into this tree. Two things landed. First, a misspelled test name at `crates/stela-drivers/src/probe.rs:4010` — `the_lapss_spi_functions_are_named_for_their_builtin_input` spelled `lpss` as `lapss` — was corrected to `the_lpss_spi_functions_are_named_for_their_builtin_input`, matching the upstream spelling and the only occurrence of that typo. Second, the test `the_command_register_is_brought_to_the_state_the_lpss_owner_accepts` was added at the end of the test module: it asserts that eight firmware register states all normalize to `COMMAND_MEMORY | COMMAND_INTX_DISABLE`, the state the LPSS owner accepts, and that an all-ones failed read does not, because normalizing a failed read leaves bits the owner refuses.

The command-register test pins the normalization the LPSS claim applies, in the crate that holds it, independent of the `lpss/tests.rs` coverage added earlier — so the property is covered twice, once for the register arithmetic and once for the probe's own expression.

Tests: `cargo test -p stela-drivers --features native-acpi --lib` all pass (1898), with both probe tests passing by name; `cargo fmt -p stela-drivers` applied. Two unrelated pre-existing failures in `usb/hid/tests.rs` (`a_boot_protocol_keyboard_takes_its_leds_like_usb_kbd_event` and `relative_and_absolute_pointer_reports_preserve_qemu_native_inputs`) were also fixed by restoring two reverted `translate.rs` changes the tests still expect: the boot-protocol keyboard LED output report (HID 1.11 Appendix B.1's one byte, as Linux `usb_kbd_event` sends it) and the guest's absolute pointer carrying five buttons instead of three.

## bug6: confirmed the touchpad click fix is present

Checked the bug6 touchpad click work against the source tree. `crates/stela-drivers/src/input/spi_hid.rs` is byte-identical to `../stambha`, and every change is in place: the `last_clicked: u8` field at `:243` initialised at `:274`, the edge-detection emission at `:955-960` that pushes `Buttons(1)` when the click starts and `Buttons(0)` when it ends (holding nothing while it stays down), the `the_click_is_reported_once_down_and_once_up` test at `:1104`, and the `four_fingers_is_the_most_a_packet_can_carry` bound test at `:1569`. The parse functions gate on the documented types (`0x0110` keyboard, `0x0210` touchpad) and dispatch by device byte, consistent with the module documentation.

No code changed this iteration; the finding is that the touchpad click fix and its tests are already carried in this tree. Tests stand: `cargo test -p stela-drivers --features native-acpi --lib` all pass (1898), with 23 in `spi_hid` including the click and finger-bound tests; `cargo fmt -p stela-drivers -- --check` is clean.

## bug6: the LPSS SPI command register is brought to what its owner accepts before the claim

Boot 105's log names the reason both built-in input functions fail, and it is the same for each: `HOST DEVICE LPSS SPI 0000:00:15.0 attach failed: Platform(Configuration)` at `:129.253` and the same for `0000:00:19.0` at `:129.259`, then `PROBE PCI failure ... Native(Refused("LPSS SPI attach failed"))`. Those two functions are the laptop's built-in keyboard and trackpad — `HOST PCI` lists `0000:00:15.0 8086:a160` and `0000:00:19.0 8086:a166` as "Intel LPSS SPI (built-in keyboard and trackpad)" — so this is why the built-in keyboard and trackpad stay dead while an external Apple trackpad or keyboard on USBC works.

The claim at `crates/stela-driver-base/src/bus/lpss.rs:357-362` reads the command register and refuses unless it holds memory decode with INTx disabled and no bus master. The firmware leaves bus master and INTX as it found them, so the register never satisfies that, and nothing in this tree's probe changed it: the probe reads BAR0, claims and maps, but never writes `COMMAND`. Upstream does, at `../stambha/crates/stela-drivers/src/probe.rs:2388-2470`, and this tree has no equivalent.

Added the normalization at `crates/stela-drivers/src/probe.rs:2392-2504`. It prepares the requester once through `services.prepare_requester`, since a preparation is unique and `claim_unmastered` would take a second one; `PreparingRequester::function_mut` is the config writer available before the stopped requester consumes the function. It reads `COMMAND`, treats all-ones as a failed read rather than a register state, and writes `command & !(MASTER | IO) | MEMORY | INTX_DISABLE`. A `CommandAdmission` refusal is reported as a policy refusal of the transition rather than a failed write, and the register is read back so a write that did not take is named as the reason the claim below refuses. Every path pushes a `Warning::Text` naming the address, the value read and the value wanted, so the next boot's log says which of the four refusals it was rather than one bare `Configuration`. The claim then consumes that same preparation through `StoppedRequester::from_stopped_pci(prepared.into_unmastered(), FunctionRole::Physical)`, keeping the original owner on refusal as `claim_unmastered` does.

Tests: `cargo test -p stela-drivers --features native-acpi --lib` all pass (1898); `cargo fmt -p stela-drivers -- --check` is clean; `cargo clippy -p stela-drivers --features native-acpi --lib` reports nothing against `probe.rs`. The existing `the_command_register_is_brought_to_the_state_the_lpss_owner_accepts` at `:5586` and `lpss/tests.rs`'s `the_normalization_brings_the_laptops_command_register_to_what_the_claim_requires` now describe the same arithmetic this probe path actually performs.

## bug6: the two built-in input functions are named apart, and the keyboard is no longer asked for a touchpad

Boot 105 shows why the two functions were indistinguishable and why the keyboard function was asked for a touchpad that is not there. `crates/stela-drivers/src/input/spi_hid.rs` carries a `location` field and a `name()` at `:464` that renders "Apple SPI keyboard/trackpad at {address}", which exists precisely so a laptop's two functions read apart rather than as one identical name, and `InputDevice::SpiHid` dispatches `name()` at `crates/stela-drivers/src/input/device.rs:83`. This tree's probe never called `set_location`, so `location` stayed `None` and both functions named themselves the same. Added `driver.set_location(address)` at `crates/stela-drivers/src/probe.rs:2537`, matching upstream at `../stambha/crates/stela-drivers/src/probe.rs:2672`.

The second defect is the touchpad query and multitouch init at `:2557-2574`, which this tree ran for both functions. The keyboard function `0xa160` holds no touchpad, so `query_tp_info` and `init_multitouch` on it can only fail, and the boot log would then carry an "SPI touchpad info query failed" warning for a device that has nothing to answer. Guarded both behind `function.device == 0xa166` at `crates/stela-drivers/src/probe.rs:2557-2584`, with the keyboard path saying "LPSS SPI {address} is the keyboard: no touchpad query" so the log names why it asked nothing. This matches upstream at `../stambha/crates/stela-drivers/src/probe.rs:2705-2730`.

Tests: `cargo test -p stela-drivers --features native-acpi --lib` all pass (1898); `cargo fmt -p stela-drivers -- --check` is clean; clippy reports nothing against `probe.rs`. With the LPSS command-register normalization and these two, the next boot's log names each built-in function by its own PCI address and asks the trackpad only for what a trackpad has.

## bug6: an attach refusal names the half that refused

Boot 105's failure line is `HOST DEVICE LPSS SPI 0000:00:15.0 attach failed: Platform(Configuration)` at `:129.253`, and that is all it says. The driver records which half of the attach refused — `last_attach_stage` at `crates/stela-drivers/src/input/spi_hid.rs:252`, set at `:323` and read at `:332` — but this tree's probe never read it, so a bus refusal could not be told apart from a controller one. Upstream reads it at `../stambha/crates/stela-drivers/src/probe.rs:2687-2697`.

Added the stage naming at `crates/stela-drivers/src/probe.rs:2547-2564`. `AttachStage::Claim` prints "in the claim, which parks and validates the function and its mapping before any register is written", `AttachStage::Controller` prints "in the controller preparation, after the claim passed", and no recorded stage prints "with no stage recorded" rather than leaving the reader to guess. The line becomes `attach failed {stage}: {error:?}`, so the next boot says whether the function or its mapping failed the claim, or whether the controller's own preparation refused after the claim passed.

Tests: `cargo test -p stela-drivers --features native-acpi --lib` all pass (1898); `cargo fmt -p stela-drivers -- --check` is clean; clippy reports nothing against `probe.rs`.

## bug6: the mapping step says which check maps BAR0 and what it read

This tree's probe claimed the LPSS SPI function and then mapped BAR0 without saying what it read or which check did the mapping, so a mapping refusal named the address and the error but not the path. Upstream says both at `../stambha/crates/stela-drivers/src/probe.rs:2616-2634`, distinguishing a BAR the mount mapped through its own window check from one this branch placed through its own reservation.

Added the line at `crates/stela-drivers/src/probe.rs:2517-2528`. It prints "mapping through the mount's window check: BAR0 low word {word}, {bytes} bytes", naming the check because the mount's window check needs the address inside a memory window — so a refusal there is about that address rather than about the controller, which the log cannot tell apart otherwise. This tree always maps through the mount, since it never places a BAR the firmware left at zero, so the line names that one path rather than branching over a `placed` this tree does not have.

Tests: `cargo test -p stela-drivers --features native-acpi --lib` all pass (1898); `cargo fmt -p stela-drivers -- --check` is clean; clippy reports nothing against `probe.rs`.

## bug6: the boot crate type-checks against the probe changes, and the disk was full

The boot crate is its own workspace and builds only for `x86_64-unknown-uefi`, so `cargo check --workspace` never reaches it and a plain `cargo check -p stela-boot` fails on its own allocator and panic handler. The probe changes above are consumed by the boot image, so they were checked the way `xtask/src/check.rs:261-270` checks them: `cargo clippy --manifest-path crates/stela-boot/Cargo.toml --locked --target x86_64-unknown-uefi --target-dir target/boot`. That lane passed — `stela-boot`, `stela-boot-core`, `stela-drivers`, `stela-soc` and the rest all check clean with the normalization, the location, the keyboard guard and the two log lines in place.

The first attempt failed with `No space left on device`, not with a code error: the filesystem was at 100% with 0 bytes available, and 11G of Rust incremental query caches under `target/` had filled it. Removed those incremental directories only — never build artifacts, never sources — which freed about 10G and let the lane finish. This is worth recording because the failure looked like a compile error and a rebuild would have kept failing the same way; `df -h /` now shows 9.5G available.

Tests: `cargo test -p stela-drivers --features native-acpi --lib` all pass (1898); `cargo fmt --all -- --check` is clean across the workspace; the boot lane's clippy check passes.

## bug6: the LPSS error variants carry their refusal, and the tests that compared them as bare names

The previous commit changed `lpss::Error::Mapping` from a unit variant to `Mapping(Refusal)` and `lpss::Error::Configuration` from a unit variant to `Configuration(u16)`, so each refusal names the check that failed and what it read. Three test files still compared those variants as bare names, which no longer compiles: `crates/stela-driver-base/src/bus/i2c/tests/timer.rs:214` compared `Spi::attach`'s error to `Error::Configuration`, `crates/stela-driver-base/src/bus/lpss/spi/tests.rs:559` compared a preparation error to `Error::Configuration`, and `crates/stela-driver-base/src/bus/lpss/tests/access.rs:72-73` compared `child_read32` and `child_write32` at `PRIVATE` to `Error::Mapping`.

The first two now use `matches!` to assert the variant without naming a field value the test does not know. The third was not merely a naming problem: `child_read32(PRIVATE)` with `PRIVATE = 0x200` trips the `offset >= PRIVATE` guard in `crates/stela-driver-base/src/bus/lpss.rs:553-555` and returns `Error::Offset`, before any provider call, so the old assertion was wrong even when `Mapping` was a unit variant. It now asserts `Err(Error::Offset)` for both the read and the write at the boundary, keeps the "invalid geometry performs no provider call" counter check, and keeps the context-denial assertion at `crates/stela-driver-base/src/bus/lpss/tests/access.rs:82-85` that sets `fail_context_at` and expects `Error::Mmio(owned::Error::Unavailable)` at an offset below `PRIVATE`.

Tests: `cargo test -p stela-driver-base --features native-acpi --lib` all pass (1291); `cargo test -p stela-drivers --features native-acpi --lib` all pass (1898); `cargo fmt --all -- --check` is clean; clippy reports nothing against `stela-driver-base`.
