<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/canvas-night.svg"><img src="assets/readme/canvas-dawn.svg" width="100%" alt="Stambha: Apple-silicon macOS, on the PC you already have. It runs the real, unmodified Apple-silicon macOS on an ordinary Intel or AMD PC, translating it as it runs. Status: NVIDIA and AMD Radeon work; Intel graphics experimental; macOS's own Wi-Fi menu works on RTL8852CE, Intel AX201 and AX211, MediaTek MT7921 and MT7922; laptops, sound and Bluetooth partly. Speed: Stambha 0.6 is about 1.5x Stela 0.5.0; V2 is being rebuilt for speed."></picture></p>
<p align="center"><a href="https://github.com/garvitsurana271/stambha/releases/latest"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-download-night.svg"><img src="assets/readme/btn-download-dawn.svg" width="32%" alt="Download Stambha"></picture></a>&nbsp;<a href="https://discord.gg/M66z9fPJy5"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-discord-night.svg"><img src="assets/readme/btn-discord-dawn.svg" width="32%" alt="Join the Discord"></picture></a>&nbsp;<a href="https://garvitsurana271.github.io/stambha/"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/readme/btn-website-night.svg"><img src="assets/readme/btn-website-dawn.svg" width="32%" alt="Website"></picture></a></p>
<p align="center"><sub>Stambha runs the real, unmodified Apple-silicon macOS on ordinary Intel and AMD PCs, desktops and laptops, from a USB stick. Free and open source.</sub></p>

<!-- SCREENSHOTS: add community showcase shots here once their owners say yes, each with "by @name" under it -->

## Coming next: Stambha 1.0

**Install macOS from Windows like a normal app. One button, no USB stick.**

- **A real app for Windows and Linux.** It checks your PC, gets macOS straight from Apple and sets it up next to the system you already have.
- **Faster.** Speed is the main work right now. Numbers follow once they're measured on real PCs.
- **Help inside the app.** Something doesn't work? Report it there, and the answer comes back there.

1.0 is in private beta with a small group of testers. Next comes a public pre-release, right here, for everyone.

**Want to know when it's out?** Press **Watch → Custom → Releases** at the top of this page, or [join the Discord](https://discord.gg/M66z9fPJy5).

## The details

| | What it means |
|---|---|
| 🖥️ **macOS on your PC** | Apple-silicon macOS boots, with GPU acceleration on NVIDIA (GTX 16, RTX 20/30/40/50) and AMD Radeon (RX 6000, 7000 and 9000) |
| ⚡ **About 1.5x faster than the code it started from** | Hundreds of translator and engine improvements, and Apple's matrix engine (AMX) running natively on your CPU |
| 🛡️ **Steady** | No Wi-Fi freezes, laptop touchpads stay working, and a macOS crash stops cleanly with the log saved |
| 📶 **macOS's own Wi-Fi menu** | Click the Wi-Fi icon, pick your network, type the password. Works on Realtek RTL8852CE, Intel AX201 and AX211, and MediaTek MT7921 and MT7922 (AMD RZ616). Experimental on Intel AX200/AX210/BE200/BE201, MediaTek MT7920/MT7925/MT7902, Realtek RTL8822CE/RTL8821CE/RTL8852BE and Broadcom BCM4350 (Dell DW1820A, WPA2 only). The Intel Wireless-AC 3165 needs the boot option `--intel-wifi-7000`, and `--intel-bluetooth-rom` for its Bluetooth |
| 🔊 **Sound and Bluetooth** | macOS plays through your PC's speakers or headphone jack, and pairs mice, keyboards, headphones and phones. Microphones don't work yet |
| 💻 **Laptops** | Touchpad, battery, lid and brightness keys are on by default. Real sleep isn't here yet |
| 🎮 **AMD & Intel graphics** | In the same download. Radeon RX 6000, RX 7000 and RX 9000 cards work, though some apps may draw wrong. Built-in graphics (Intel Iris Xe and UHD, and Ryzen) are experimental: they reach the desktop on some PCs |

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
2. **Make the USB stick:** run `stambha create` and pick your stick. Already have one? `stambha update` keeps your macOS.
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
| GPU | NVIDIA GeForce GTX 16 or RTX 20/30/40/50 series. Laptops with a MUX switch: use dGPU-only mode. AMD Radeon RX 6000, 7000 or 9000. Built-in Intel and Ryzen graphics: experimental |
| Disk | NVMe, or SATA in AHCI mode, with **60 GB or more of unallocated space** (shrink a partition, leave the space empty) |
| Network | Ethernet (Intel, Realtek, Broadcom, Aquantia, Qualcomm Atheros, common USB adapters) or Wi-Fi: the cards listed above. To install over Wi-Fi, pick a network in the boot menu first. Broadcom Wi-Fi: only the BCM4350 (DW1820A, 14e4:43a3), experimental and WPA2 only. No cable or Wi-Fi? Plug in an Android phone and turn on USB tethering before you start the PC (experimental). iPhone USB tethering: experimental, on by default: the iPhone must already trust this PC and have Personal Hotspot on before you start the PC; `--no-iphone-tethering` turns it off |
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

- **0.6.7 (out now):** see the [full changelog](https://github.com/garvitsurana271/stambha/releases/tag/v0.6.7)
- **1.0:** the app, the install without a USB stick, the speed work and real sleep: [see above](#coming-next-stambha-10)

## Contributing

Pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). Testing on your hardware and posting a hardware
report helps just as much. Questions: the **#faq** channel on [Discord](https://discord.gg/M66z9fPJy5). Bugs:
[open an issue](https://github.com/garvitsurana271/stambha/issues/new/choose).

<a href="https://github.com/garvitsurana271/stambha/graphs/contributors"><img src="https://contrib.rocks/image?repo=garvitsurana271/stambha" alt="Contributors"></a>

**Support Stambha:** Stambha is free for everyone. If it made your PC more fun, you can
[support it here](https://garvitsurana271.github.io/stambha/support/).

## Credits

- Stambha is created and maintained by **Garvit Surana** ([@garvitsurana271](https://github.com/garvitsurana271)).
- The Wi-Fi driver is a Rust port of Linux's `rtw89` by Realtek and the Linux wireless developers; the experimental
  Broadcom BCM4350 driver ports Linux's `brcmfmac` (Broadcom Corporation, ISC licence).
- Stambha started from open-source code by Stela, Mesa, Linux and LLVM: see [NOTICE](NOTICE).
- Code from [rqffael](https://github.com/rqffael), [Cheering19](https://github.com/Cheering19), [MGKFN](https://github.com/MGKFN),
  [BluePhi09](https://github.com/BluePhi09), [MiniSkoot32](https://github.com/MiniSkoot32) (the `stambha readme`, `license` and `notice`
  commands), [gqm321](https://github.com/gqm321), [meuhland](https://github.com/meuhland), [G-Nug85](https://github.com/G-Nug85),
  Android-Artisan, [justpainful](https://github.com/justpainful) and [CiccioBro17](https://github.com/CiccioBro17).
- Everyone who tests and sends a log.

## Legal

Stambha is an independent project. It is not affiliated with, authorized or endorsed by Apple Inc. Apple, Mac and macOS are trademarks of Apple Inc.

Stambha contains no Apple software. You are responsible for following Apple's software license agreement and terms of
use. Stambha's code is GPL-2.0-or-later; files whose SPDX line says otherwise keep their own terms. The boot program
contains Linux code and is distributed as a whole under GPL-2.0-only; [NOTICE](NOTICE) gives the terms for each program.
See [LICENSE](LICENSE).

<p align="center"><sub>स्तम्भ (stambha): "pillar", as in the Ashoka pillars.</sub></p>
