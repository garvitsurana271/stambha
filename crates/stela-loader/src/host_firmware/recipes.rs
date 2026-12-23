//! Reproducible vendor resources selected by exact observed consumer requests.
//! Firmware is downloaded separately; no vendor image is embedded here.
use super::{
    Error, MAX_TOTAL_BYTES, fail,
    requirements::{Inventory, Request, read_by_boot},
};
use alloc::{format, vec::Vec};
use stela_driver_core::firmware::{Requirement, Target};

pub const LINUX_FIRMWARE: &str = "https://gitlab.com/kernel-firmware/linux-firmware";
/// The same repository on git.kernel.org, which holds every pinned commit.
pub const LINUX_FIRMWARE_KERNEL_ORG: &str =
    "https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git";
/// The r8169 files and their notice: linux-firmware 20261019, which holds
/// every file the driver loads, the older ones byte for byte as at earlier
/// commits, and keeps the notice under `LICENSES/`.
pub const REALTEK_REVISION: &str = "a2dcb924f0897368b0b4f305cbf9808cdda90ce0";
pub const INTEL_RSA_REVISION: &str = "711d3297bac870af42088a467459a0634c1970ca";
pub const WIFI_FIRMWARE_REVISION: &str = "59f9fc2ef8d1e312d2a613d4e1ffad2ff31a0a01";
/// MT7925 Bluetooth build 20260605184935. On this PC's controller
/// (13d3:3602) builds 20260813113236 and 20261016233221 complete download and
/// FUNC_CTRL but never answer HCI Reset, under Linux btmtk exactly as here;
/// this build answers it under both.
pub const MT7925_BLUETOOTH_REVISION: &str = "2d70539375587a68bdef08fec2e0e1a51698c93a";
pub const GSP_REVISION: &str = "1987bb2044a6c2d68c39d01c360bdbe17f1eb60c";
/// NVIDIA's open GPU kernel modules repository, whose generated `bindata`
/// sources hold the signed bootloader and GSP-FMC images of each release.
pub const NVIDIA_OPEN_GPU: &str = "https://github.com/NVIDIA/open-gpu-kernel-modules";
/// NVIDIA's Linux x86_64 driver releases, one directory per release.
pub const NVIDIA_LINUX_DRIVER: &str = "https://download.nvidia.com/XFree86/Linux-x86_64";
/// The US mirror of [`NVIDIA_LINUX_DRIVER`], asked second.
pub const NVIDIA_LINUX_DRIVER_MIRROR: &str = "https://us.download.nvidia.com/XFree86/Linux-x86_64";

/// Where the files of a GSP-RM release come from.
#[derive(Clone, Copy, Debug)]
pub enum GspOrigin {
    /// linux-firmware at [`GSP_REVISION`], under its `LICENCE.nvidia`.
    LinuxFirmware,
    /// NVIDIA's own publication of the release, which linux-firmware does
    /// not have.
    Nvidia(&'static NvidiaGsp),
}

/// A chip family's GSP-RM release as NVIDIA publishes it: the bootloader
/// and GSP-FMC images are built from open-gpu-kernel-modules' generated
/// sources at the release's tag, the format linux-firmware's own files of
/// earlier releases have; the GSP-RM image is the first file of the driver
/// installer's `zstd` tar stream, cut out of a pinned byte range of it. Each
/// download and each image is pinned by length and SHA-256.
#[derive(Debug)]
pub struct NvidiaGsp {
    /// The chip the `bindata` arrays are named after, as in
    /// `kgspBinArchiveGspRmBoot_GB202_ucode_image_prod_data`.
    pub bindata_chip: &'static str,
    /// The generated source holding the bootloader's descriptor and image.
    pub bootloader_source: Artifact,
    /// The generated source holding the GSP-FMC's hash, signature, public
    /// key and image.
    pub fmc_source: Artifact,
    /// The installer's first `length` bytes from `installer_offset`, where
    /// its `zstd` stream starts, of `installer_length`.
    pub installer_prefix: Artifact,
    pub installer_offset: u64,
    pub installer_length: u64,
    /// The bootloader, the GSP-FMC and the GSP-RM image, as the stick holds
    /// them under nouveau's names.
    pub images: [Recipe; 3],
}

/// Which of an [`NvidiaGsp`]'s images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvidiaPart {
    Bootloader,
    Fmc,
    Gsp,
}

impl NvidiaGsp {
    /// The download `part` is made from.
    pub fn source(&self, part: NvidiaPart) -> &Artifact {
        match part {
            NvidiaPart::Bootloader => &self.bootloader_source,
            NvidiaPart::Fmc => &self.fmc_source,
            NvidiaPart::Gsp => &self.installer_prefix,
        }
    }
}

/// One GSP-RM release and the chip families (`gsp` directories, see
/// [`gsp_directory`]) nouveau runs it on. nouveau's firmware list names one
/// release per family; a test checks that its source names the same
/// releases as this table. A further release is one row here, with an
/// [`NvidiaGsp`] when linux-firmware does not have it.
#[derive(Debug)]
pub struct GspRelease {
    pub release: &'static str,
    pub directories: &'static [&'static str],
    pub origin: GspOrigin,
}

/// Every GSP-RM release nouveau takes. GeForce Blackwell takes 570.211.01:
/// 570.144 refuses GSP_RM_ALLOC on the RTX 5060 (GB206), and its supported
/// list lacks every GB206 and GB207 board and the newer GB202, GB203 and
/// GB205 boards (RTX PRO 4000 to 5000 Blackwell, RTX 5070 Laptop), which
/// 570.211.01 adds. 570.211.01 adds no Turing to Hopper board, so the other
/// families stay on linux-firmware's 570.144.
pub const GSP_RELEASES: [GspRelease; 2] = [
    GspRelease {
        release: "570.144",
        directories: &[
            "tu102", "tu116", "ga100", "ga102", "ad102", "gh100", "gb100",
        ],
        origin: GspOrigin::LinuxFirmware,
    },
    GspRelease {
        release: "570.211.01",
        directories: &["gb202"],
        origin: GspOrigin::Nvidia(&GB20X_570_211_01),
    },
];

/// The files of a release, of which each chip family has some.
const GSP_KINDS: [&str; 6] = [
    "booter_load",
    "booter_unload",
    "bootloader",
    "fmc",
    "gen_bootloader",
    "gsp",
];
/// wireless-regdb, the source of the regulatory database every Wi-Fi
/// adapter's scans and transmissions answer to.
pub const WIRELESS_REGDB: &str =
    "https://git.kernel.org/pub/scm/linux/kernel/git/wens/wireless-regdb.git";
/// The pinned wireless-regdb commit.
pub const WIRELESS_REGDB_REVISION: &str = "389b9b702cf9018e9a9078ccc4fa8eaae2e054e3";
const KERNEL_ORG_GIT: &str = "https://git.kernel.org/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Artifact {
    pub source: &'static str,
    pub revision: &'static str,
    pub member: &'static str,
    pub length: usize,
    pub sha256: &'static str,
}

impl Artifact {
    /// The member at the pinned revision: cgit's `plain` form on
    /// git.kernel.org, raw GitHub for open-gpu-kernel-modules, a release
    /// directory's file for NVIDIA's drivers, and GitLab's `raw` form
    /// elsewhere. An image built from NVIDIA's release is fetched as the
    /// download it is made from ([`NvidiaGsp::source`]).
    pub fn url(&self) -> alloc::string::String {
        if let Some((release, part)) = nvidia_gsp(self) {
            return release.source(part).url();
        }
        if self.source.starts_with(KERNEL_ORG_GIT) {
            format!("{}/plain/{}?h={}", self.source, self.member, self.revision)
        } else if self.source == NVIDIA_OPEN_GPU {
            format!(
                "https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/{}/{}",
                self.revision, self.member
            )
        } else if self.source == NVIDIA_LINUX_DRIVER {
            format!("{}/{}/{}", self.source, self.revision, self.member)
        } else {
            format!("{}/-/raw/{}/{}", self.source, self.revision, self.member)
        }
    }
    /// Every source of the member at the pinned revision, the one to try
    /// first first: linux-firmware's git.kernel.org repository, then its
    /// GitLab mirror, whose unauthenticated traffic has an hourly per-IP
    /// limit; NVIDIA's primary, then US download host for its drivers. The
    /// pinned hash is checked whichever answers.
    pub fn urls(&self) -> Vec<alloc::string::String> {
        if let Some((release, part)) = nvidia_gsp(self) {
            return release.source(part).urls();
        }
        if self.source == LINUX_FIRMWARE {
            alloc::vec![
                format!(
                    "{LINUX_FIRMWARE_KERNEL_ORG}/plain/{}?id={}",
                    self.member, self.revision
                ),
                self.url(),
            ]
        } else if self.source == NVIDIA_LINUX_DRIVER {
            alloc::vec![
                self.url(),
                format!(
                    "{NVIDIA_LINUX_DRIVER_MIRROR}/{}/{}",
                    self.revision, self.member
                ),
            ]
        } else {
            alloc::vec![self.url()]
        }
    }

    pub fn verify(&self, bytes: &[u8]) -> Result<(), Error> {
        use stela_crypto::{Sha256, digest::Digest};
        self.check_digest(bytes.len(), || Sha256::digest(bytes).into())
    }

    /// Check an image whose immutable catalogue already computed its digest.
    pub fn verify_digest(&self, length: usize, digest: [u8; 32]) -> Result<(), Error> {
        self.check_digest(length, || digest)
    }

    fn check_digest(&self, length: usize, digest: impl FnOnce() -> [u8; 32]) -> Result<(), Error> {
        if length != self.length || hex::encode(digest()) != self.sha256 {
            return Err(Error(format!(
                "pinned host firmware artifact differs: {}",
                self.member
            )));
        }
        Ok(())
    }
}

const LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: REALTEK_REVISION,
    member: "LICENSES/LICENSE.r8169",
    length: 219,
    sha256: "f9689ba2640d61e7b4527ad84cbfa6a9f0ec11484e2c9f6b5500197e22c27ecd",
};

#[derive(Clone, Copy, Debug)]
pub struct Recipe {
    pub image: Artifact,
    pub license: &'static Artifact,
    // The ordered consumer predicates mirror the currently implemented native
    // Realtek revision table. They validate an observed XID, never manufacture
    // manifest bindings for all values a mask could match.
    consumer: Consumer,
}

#[derive(Clone, Copy, Debug)]
enum Consumer {
    Realtek {
        mask: u16,
        value: u16,
    },
    /// A chip whose XID is the extended marker (`7c8` under `7cf`) and whose
    /// extended word classifies as zero, as r8169's RTL9151AS check reads it.
    RealtekExtended,
    /// An RTL8153 or RTL8156 USB adapter whose TCR version register reads
    /// one of `versions`, as r8152's `rtl_fw_init` picks the file.
    RealtekUsb {
        versions: &'static [u16],
    },
    IntelRsa,
    IntelTlv,
    IntelRom,
    Wifi,
    Nouveau,
    #[cfg(any(feature = "xe-port", feature = "i915-port"))]
    Xe,
    #[cfg(any(feature = "xe-port", feature = "i915-port"))]
    I915,
    #[cfg(feature = "amdgpu-port")]
    Amdgpu,
}

const fn realtek(
    member: &'static str,
    length: usize,
    sha256: &'static str,
    xid_mask: u16,
    xid_value: u16,
) -> Recipe {
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: REALTEK_REVISION,
            member,
            length,
            sha256,
        },
        license: &LICENSE,
        consumer: Consumer::Realtek {
            mask: xid_mask,
            value: xid_value,
        },
    }
}

/// Every Realtek PCI device ID under which the r8169 driver loads a file,
/// aliases included: all of `stela_driver_net::realtek::PCI_DEVICES` but
/// the RTL8169's, whose chips load none. A boot that finds one reads the
/// Realtek files, and a request under one is answered by its XID.
pub const REALTEK_PCI_DEVICES: &[u16] = &[
    0x8161, 0x8168, 0x8125, 0x8126, 0x2502, 0x2600, 0x8129, 0x8162, 0x8167, 0x3000, 0x5000, 0x0e10,
];

pub const REALTEK: &[Recipe] = &[
    realtek(
        "rtl_nic/rtl8126a-3.fw",
        13232,
        "18ffaf3b873d217bf780503a80f04fe2b03c088ba2d0c2a3d626145cb8e53b26",
        0x7cf,
        0x64a,
    ),
    realtek(
        "rtl_nic/rtl8126a-2.fw",
        29248,
        "2ffa201aa7dec5e3726e268a10342b175ae8de4fa9f39f535bbbbf5cb8245879",
        0x7cf,
        0x649,
    ),
    realtek(
        "rtl_nic/rtl8125bp-2.fw",
        752,
        "70010caccdb0d87461f26d77a15f86615dc970549126cf17db01a7f43baf5287",
        0x7cf,
        0x681,
    ),
    realtek(
        "rtl_nic/rtl8125cp-1.fw",
        1728,
        "22d01a77f530d0bb95818b2aac138a55e656eab303380b6c75c8b7e46275c412",
        0x7cf,
        0x708,
    ),
    realtek(
        "rtl_nic/rtl9151a-1.fw",
        640,
        "b18901d05fd533567163151420828f59bf3d23574a4db8a0e889e22b878225e0",
        0x7cf,
        0x68b,
    ),
    // The RTL9151AS, whose primary XID marker defers to its extended word.
    Recipe {
        consumer: Consumer::RealtekExtended,
        ..realtek(
            "rtl_nic/rtl9151a-1.fw",
            640,
            "b18901d05fd533567163151420828f59bf3d23574a4db8a0e889e22b878225e0",
            0,
            0,
        )
    },
    realtek(
        "rtl_nic/rtl8125k-1.fw",
        8096,
        "3764d236c0e0dce55ac0570923c66d86e984509487b5740a75ec62f9242fd234",
        0x7cf,
        0x68a,
    ),
    realtek(
        "rtl_nic/rtl8125d-2.fw",
        6800,
        "c1cb0d358ca985b0d45584612143fd93613d567064702e265bfb370e99c90e35",
        0x7cf,
        0x689,
    ),
    realtek(
        "rtl_nic/rtl8125d-1.fw",
        17168,
        "bc3c82939f02df2f58a17e7354096375001a80a5c1ca3f459c555d5a7d42bf1b",
        0x7cf,
        0x688,
    ),
    realtek(
        "rtl_nic/rtl8125b-2.fw",
        3328,
        "529bf1c25c97ff52b401090d00ff89cc22351012336e5a0c9662728a3ee909ef",
        0x7cf,
        0x641,
    ),
    realtek(
        "rtl_nic/rtl8125a-3.fw",
        3456,
        "3f6c328af0ceff5969c729edf0f535e8bb2a9b9e05d15b6be3199a3e6d421b99",
        0x7cf,
        0x609,
    ),
    realtek(
        "rtl_nic/rtl8168g-2.fw",
        4896,
        "f878ec719f78e0b104bc73362a9862611858bec893f58a1b3b289a0a57d71d25",
        0x7cf,
        0x4c0,
    ),
    realtek(
        "rtl_nic/rtl8168g-3.fw",
        832,
        "e4d5e62b0a5a097af34c7aa3c55f634fd5be2c232e02c6b983ebd7e699cb27e9",
        0x7cf,
        0x509,
    ),
    realtek(
        "rtl_nic/rtl8411-2.fw",
        1040,
        "80dbdacba4d5dfee46b6c2b4e433f6f2eeb756d29ad46bf2362ba20c8ec594b1",
        0x7cf,
        0x5c8,
    ),
    realtek(
        "rtl_nic/rtl8168h-2.fw",
        976,
        "0b4beab008e308f28296c13188ee23edfeff7d865e398a7ade170495c8cec7e6",
        0x7cf,
        0x541,
    ),
    // The RTL8168M runs the RTL8168H's file.
    realtek(
        "rtl_nic/rtl8168h-2.fw",
        976,
        "0b4beab008e308f28296c13188ee23edfeff7d865e398a7ade170495c8cec7e6",
        0x7cf,
        0x6c0,
    ),
    realtek(
        "rtl_nic/rtl8168fp-3.fw",
        336,
        "c526c06aa0ab8d9b57ba2b730bb1e40a1c3513f8591e238dceb2e0f45210ed27",
        0x7cf,
        0x54a,
    ),
    realtek(
        "rtl_nic/rtl8411-1.fw",
        2112,
        "e66a3183787c80987e1e36c9f7d4b2c3cd5d976640b83f462702f914febc4b38",
        0x7c8,
        0x488,
    ),
    realtek(
        "rtl_nic/rtl8168f-2.fw",
        1232,
        "5586b2093502f7dec762f23091fa90d6d8731e7d873509072ce2eae23ab8ee99",
        0x7cf,
        0x481,
    ),
    realtek(
        "rtl_nic/rtl8168f-1.fw",
        3424,
        "ed3794c651d38b807168c7c49431bb8036922b16766588c520a20287f277615d",
        0x7cf,
        0x480,
    ),
    realtek(
        "rtl_nic/rtl8168e-1.fw",
        5500,
        "c38d6818a99336c8e43883bbc136f9fab3b1b470ec0e86c61bf5dac617fe94bd",
        0x7cf,
        0x2c1,
    ),
    realtek(
        "rtl_nic/rtl8168e-2.fw",
        3920,
        "0a489929b270df1533645a75d55ff357fd66e42057aa4e198ab738930de39386",
        0x7c8,
        0x2c0,
    ),
    realtek(
        "rtl_nic/rtl8168d-1.fw",
        1492,
        "ded779f55b3fc5bb8576b2d2b6c724581c72160b3c2f88e33b42dc6c2c4e70b0",
        0x7cf,
        0x281,
    ),
    realtek(
        "rtl_nic/rtl8168d-2.fw",
        1324,
        "35dd68c01a7b24f6e554bd2c0b9cf57cf962a826651f66e75ffcea37cf2c3bb9",
        0x7c8,
        0x280,
    ),
    realtek(
        "rtl_nic/rtl8168e-3.fw",
        3872,
        "1287fdd82ff2f60d75c9970c108b49cfd11456ad3fe29c9666b8539a35777dbf",
        0x7c8,
        0x2c8,
    ),
];

/// The r8152 files' notice at the r8169 files' revision, as WHENCE names
/// it for them.
const REALTEK_USB_LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: REALTEK_REVISION,
    member: "LICENSES/LICENCE.rtlwifi_firmware.txt",
    length: 2115,
    sha256: "a61351665b4f264f6c631364f85b907d8f8f41f8b369533ef4021765f9f3b62e",
};

const fn realtek_usb(
    member: &'static str,
    length: usize,
    sha256: &'static str,
    versions: &'static [u16],
) -> Recipe {
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: REALTEK_REVISION,
            member,
            length,
            sha256,
        },
        license: &REALTEK_USB_LICENSE,
        consumer: Consumer::RealtekUsb { versions },
    }
}

/// The r8152 PHY and MAC patches. The driver starts a chip without its
/// file, as r8152 does, but runs it as Realtek tuned it only with one.
/// USB adapters are not on PCI before the boot's own USB stack runs, so a
/// boot always reads these files, about 17 KB in all.
pub const REALTEK_USB: &[Recipe] = &[
    realtek_usb(
        "rtl_nic/rtl8153a-2.fw",
        1768,
        "7d4f422ec0e8141576c1b486fe6b7c6ce8ec9ea1f650815fd4058878c038366d",
        &[0x5c10],
    ),
    realtek_usb(
        "rtl_nic/rtl8153a-3.fw",
        1440,
        "c7099a1b0fc80e02ff7276aacbb08b5771e2f5c763fb76a7a8df3a89d58d8208",
        &[0x5c20],
    ),
    realtek_usb(
        "rtl_nic/rtl8153a-4.fw",
        1184,
        "99a05414fc0ae3b99a453d73b5cae90bfa6d371320f78011fc58cb03a33e2a09",
        &[0x5c30],
    ),
    realtek_usb(
        "rtl_nic/rtl8153b-2.fw",
        1880,
        "137c9c752e8648ecfcf3b74ffc7d675c098145c222e2969721e6257af31716bc",
        &[0x6010],
    ),
    realtek_usb(
        "rtl_nic/rtl8153c-1.fw",
        832,
        "bbe5f74bd2625b71c9a70e0588472ef670b5eeb65f83b1202cd25b3381720a3f",
        &[0x6400],
    ),
    realtek_usb(
        "rtl_nic/rtl8156a-2.fw",
        4024,
        "7b50f4a307bde7b3f384935537c4d9705457fa42613eb0003ffbc4e19461a1e0",
        &[0x7030],
    ),
    realtek_usb(
        "rtl_nic/rtl8156b-2.fw",
        5776,
        "5a3b21e27305876af8eac4b9bd11a821487b338e4ac1b58b8be8d23467d3f91f",
        &[0x7410, 0x7420],
    ),
];

const INTEL_LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: INTEL_RSA_REVISION,
    member: "LICENCE.ibt_firmware",
    length: 2040,
    sha256: "5181b0b51efc79d5acb2c9bb92042878fdbad97a92114d4ab5e32e2b5b52fce4",
};
pub const INTEL_RSA: &[Recipe] = &[
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: INTEL_RSA_REVISION,
            member: "intel/ibt-20-1-3.sfi",
            length: 716180,
            sha256: "1c8f0dac48d108c0d36f4297119857465d2830b35f3b4f697995f94a32f36db0",
        },
        license: &INTEL_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: INTEL_RSA_REVISION,
            member: "intel/ibt-20-1-3.ddc",
            length: 70,
            sha256: "597f26161c81a2ba899d42c1aafdedc427b20b00cb6ce157587814166ff178a0",
        },
        license: &INTEL_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    // Jefferson Peak's, the Wireless-AC 9560/9462 (8087:0aaa, variant
    // 0x11, hardware revision 0x10, firmware revision 1), which italiano's
    // i7-8560U asked for (0.6.5 test 4, 2026-12-06): with none its
    // controller stayed in its boot loader and the guest had the model.
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: INTEL_RSA_REVISION,
            member: "intel/ibt-17-16-1.sfi",
            length: 653852,
            sha256: "a47758dcf9091bd09779127f64cf105d5f3f85fc8aff251fabf0d5c27e088224",
        },
        license: &INTEL_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: INTEL_RSA_REVISION,
            member: "intel/ibt-17-16-1.ddc",
            length: 14,
            sha256: "a251dac7382530032a8e74460edc5e22212437f70c5f57be101fb19e637aa5a8",
        },
        license: &INTEL_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    // The AX201's (8087:0026, variant 0x13), which lecionder's i7-11800H
    // and YTBrokenPC183 asked for (2026-11-25 to 11-30); linux-firmware has
    // it at the TLV files' revision, not at the one above, and links the
    // AX201's other loader names to it ([`select_intel_rsa`]). Its DDC is
    // ibt-0040-0041's, byte for byte.
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-19-0-4.sfi",
            length: 801412,
            sha256: "2e6a2027b9eeb3aa94255f10752bb828077739104b8be6769c7500322edddfd6",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-19-0-4.ddc",
            length: 9,
            sha256: "fe272982577efdc289cfe3e8bedafca607c0b7d6c9df1aab1880e22ef930d077",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    // The Wireless-AC 9260's (8087:0025, variant 0x12), by its two hardware
    // revisions, and the Wireless 8265's and 8260's (8087:0a2b, variants 12
    // and 11), which btintel names by the device revision instead. The
    // driver took these USB IDs and found no file, so it failed at each
    // boot. The 9260's DDCs are the AX201's and the 9560's, byte for byte.
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-18-16-1.sfi",
            length: 675500,
            sha256: "a0604a0685a322e0ab2c3bd019bf862498c7b2b440ca6f515e0c8d7f849ac517",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-18-16-1.ddc",
            length: 9,
            sha256: "fe272982577efdc289cfe3e8bedafca607c0b7d6c9df1aab1880e22ef930d077",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-18-0-1.sfi",
            length: 625216,
            sha256: "43f033a45d3e594ca135eba95774d7e15ab7f5f868eecc20e14724cb9200a4cd",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-18-0-1.ddc",
            length: 14,
            sha256: "a251dac7382530032a8e74460edc5e22212437f70c5f57be101fb19e637aa5a8",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-12-16.sfi",
            length: 584092,
            sha256: "75b8b8cc10abd616a96066bce9ce62be80ebc293d6a4e9a0a11c3ecc5d3ca373",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-12-16.ddc",
            length: 14,
            sha256: "3ca252ad20e8f76d6d906536bf9e5abe6654c657183584a48e90a0dcf40ac4d5",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-11-5.sfi",
            length: 586916,
            sha256: "62e0ffb26d8f04adb5b9a2838ec7c60840bdabb38c024a98b905b991ed08e000",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-11-5.ddc",
            length: 18,
            sha256: "9e57302abc15ac991b71350705c4b5060f69c7111813bc5034704f6edea30872",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRsa,
    },
];

/// At [`WIFI_FIRMWARE_REVISION`], Intel's license file lives under `LICENSES/`
/// (same 2040-byte text and SHA-256 as [`INTEL_LICENSE`]).
const INTEL_TLV_LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: WIFI_FIRMWARE_REVISION,
    member: "LICENSES/LICENCE.ibt_firmware",
    length: 2040,
    sha256: "5181b0b51efc79d5acb2c9bb92042878fdbad97a92114d4ab5e32e2b5b52fce4",
};
const fn intel_rom(member: &'static str, length: usize, sha256: &'static str) -> Recipe {
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member,
            length,
            sha256,
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelRom,
    }
}

/// The patches of Stone Peak's ROM, the Bluetooth of the Wireless 3165 and
/// 7265 (8087:0a2a): one for each ROM version linux-firmware names, and the
/// default Linux takes for any other.
pub const INTEL_ROM: &[Recipe] = &[
    intel_rom(
        "intel/ibt-hw-37.8.10-fw-1.10.2.27.d.bseq",
        31056,
        "c5a52ca5ef578669cf3696096541f2608ba12af792dccf32a9accaa806964f94",
    ),
    intel_rom(
        "intel/ibt-hw-37.8.10-fw-1.10.3.11.e.bseq",
        39295,
        "25c925605ebb06751719a17543f4421f7dc26c5f4074abce0ec6fbe67feeb8e1",
    ),
    intel_rom(
        "intel/ibt-hw-37.8.10-fw-22.50.19.14.f.bseq",
        46893,
        "4a95c20b26d159452c56ef888a18c6e08f9b71611d2cd66d02c6e2725767de61",
    ),
    intel_rom(
        "intel/ibt-hw-37.8.bseq",
        96,
        "d2b42d7456fdb70cead060b4e169135f4872339a3335db5734a6f0f1626aaf43",
    ),
];
pub const INTEL_TLV: &[Recipe] = &[
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0040-0041.sfi",
            length: 721052,
            sha256: "f14d059858623283f9e1bca3c9f5c5edc272cf538959d8f194327e3a9af5a75a",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0040-0041.ddc",
            length: 9,
            sha256: "fe272982577efdc289cfe3e8bedafca607c0b7d6c9df1aab1880e22ef930d077",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    // Meteor Lake's core (Magnetor) with the AX211's Garfield Peak radio
    // (8087:0033), which cranberry314's Core Ultra 5 125H asked for
    // (2026-12-05); its DDC is ibt-0040-0041's, byte for byte.
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0180-0041.sfi",
            length: 826428,
            sha256: "0e925583b92c63915fb38246d2ef312a0c3152f18a97a3ab914fda0555848fc7",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0180-0041.ddc",
            length: 9,
            sha256: "fe272982577efdc289cfe3e8bedafca607c0b7d6c9df1aab1880e22ef930d077",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    // Arrow Lake's BlazarU core with the Wi-Fi 7 Fillmore Peak radio
    // (8087:0037), which a Core Ultra 9 285H asked for (2026-12-05).
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0093-0291.sfi",
            length: 985652,
            sha256: "2b4671c49992845877541e0d780bff77ea6f6a02134b5503d1b4531367397f0f",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0093-0291.ddc",
            length: 4,
            sha256: "e0fb10fe29f60607d6507ced3f697492d9611f62c4765feaee59c4bd4101d3e7",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    // The file linux-firmware links ibt-1040-4150 to, which an AX201-class
    // controller (8087:0026) asked for by that name in someone12345656657's
    // boot (2026-12-02) ([`select_intel_tlv`]): ibt-0040-0041's bytes.
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-1040-0041.sfi",
            length: 721052,
            sha256: "f14d059858623283f9e1bca3c9f5c5edc272cf538959d8f194327e3a9af5a75a",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-1040-0041.ddc",
            length: 9,
            sha256: "fe272982577efdc289cfe3e8bedafca607c0b7d6c9df1aab1880e22ef930d077",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    // The discrete AX210's (8087:0032) and BE200's (8087:0036): the driver
    // took both USB IDs and found no file. The DDCs are ibt-0040-0041's and
    // ibt-0093-0291's, byte for byte.
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0041-0041.sfi",
            length: 713524,
            sha256: "2e5f11ecc302e10dba51e9e07babef1b6d5c2a2359c695f1a23836552271d906",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0041-0041.ddc",
            length: 9,
            sha256: "fe272982577efdc289cfe3e8bedafca607c0b7d6c9df1aab1880e22ef930d077",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0291-0291.sfi",
            length: 978976,
            sha256: "ab04144f4b05dbd7baa2e3b0def81b87e27652accc35193582468f570f606018",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member: "intel/ibt-0291-0291.ddc",
            length: 4,
            sha256: "e0fb10fe29f60607d6507ced3f697492d9611f62c4765feaee59c4bd4101d3e7",
        },
        license: &INTEL_TLV_LICENSE,
        consumer: Consumer::IntelTlv,
    },
];

const WIFI_FIRMWARE_LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: WIFI_FIRMWARE_REVISION,
    member: "LICENSES/LICENCE.iwlwifi_firmware",
    length: 2046,
    sha256: "16d5040c7cf851fc693b7542e20870935b99802533ea1bfd231c377a2305e5c5",
};
const MEDIATEK_LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: WIFI_FIRMWARE_REVISION,
    member: "LICENSES/LICENCE.mediatek",
    length: 561,
    sha256: "a90d3f66704d85889945fec5525ea77622549da83aced1aac99828383f8f1805",
};

/// A notice carries its image's revision, so the MT7925 pin has its own.
const MT7925_BLUETOOTH_LICENSE: Artifact = Artifact {
    revision: MT7925_BLUETOOTH_REVISION,
    ..MEDIATEK_LICENSE
};

/// `LICENCE.broadcom_bcm43xx`, which linux-firmware's WHENCE names for the
/// brcmfmac PCIe images ("Redistributable").
const BROADCOM_WIFI_LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: WIFI_FIRMWARE_REVISION,
    member: "LICENSES/LICENCE.broadcom_bcm43xx",
    length: 4178,
    sha256: "b16056fc91b82a0e3e8de8f86c2dac98201aa9dc3cbd33e8d38f1b087fcec30d",
};

const fn wifi(
    member: &'static str,
    length: usize,
    sha256: &'static str,
    license: &'static Artifact,
) -> Recipe {
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: WIFI_FIRMWARE_REVISION,
            member,
            length,
            sha256,
        },
        license,
        consumer: Consumer::Wifi,
    }
}
const fn intel_wifi(member: &'static str, length: usize, sha256: &'static str) -> Recipe {
    wifi(member, length, sha256, &WIFI_FIRMWARE_LICENSE)
}
const fn mediatek_wifi(member: &'static str, length: usize, sha256: &'static str) -> Recipe {
    wifi(member, length, sha256, &MEDIATEK_LICENSE)
}

/// Each image the Intel driver asks for, with the PNVM beside it. The driver
/// names a bare file, as `iwlwifi` does.
pub const INTEL_WIFI: &[Recipe] = &[
    // The Wireless-AC 3165's, `IWL7265D_UCODE_API_MAX`.
    intel_wifi(
        "intel/iwlwifi/iwlwifi-7265D-29.ucode",
        1036312,
        "c52bcaa0595f64d5fb32b7db3dd4b832ea7bf78f1037bcafc19d9c0f5c5c617e",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-cc-a0-77.ucode",
        1368100,
        "1866a58a1daee56b120362122d5f7548b443b53d33f2558a7e4407d58fd27dab",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-Qu-b0-hr-b0-77.ucode",
        1406576,
        "df005896aafdf5eb9c427033781890a58c7ab97a8dc1e1ea6b8df4eefc033a9d",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-Qu-c0-hr-b0-77.ucode",
        1406592,
        "a250e179666288396e19ff15c307edfe8f089341c8713a22b457b7304fc1a6fe",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-QuZ-a0-hr-b0-77.ucode",
        1406720,
        "39d79587dd035bc84172b6bcf6de81217560088b0ceb06304d5121ba56db8d83",
    ),
    // Jefferson Peak's, the integrated Wireless-AC 9560, 9462 and 9461 on the
    // MACs of the AX201 and the AX211 (`cfg/rf-jf.c`, API 77 alone).
    intel_wifi(
        "intel/iwlwifi/iwlwifi-Qu-b0-jf-b0-77.ucode",
        1323296,
        "b66c0551a5c6c3db23d32d05914ee5450ed1af98e4c4723d04906db443cc9c5e",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-Qu-c0-jf-b0-77.ucode",
        1323312,
        "d54ea577cc799b2e53b55fc320f6d9b6742d6582af7359fed21c89495d315077",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-QuZ-a0-jf-b0-77.ucode",
        1323320,
        "5a9aef304c60d92b26878bf0c7e0c138776b71e5ce772de2f0fb7455d5340478",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-so-a0-jf-b0-77.ucode",
        1446036,
        "9dccba0a8ba98483cb8385398d013b693b5b37cbff9402763ba215cc4921386c",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-so-a0-hr-b0-89.ucode",
        1527004,
        "6c4a1b2b4720865ee954a055b5aac19377187b142e1b7c5567524c61445bde20",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-ty-a0-gf-a0-89.ucode",
        1679080,
        "792478ef7752595525379a5068e2d47e310a2c344636b7df866c54746ced1dc0",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-ty-a0-gf-a0.pnvm",
        55020,
        "9697e327f8171454b3c19b1ec9449753d5b934d4e91722f469616818a6d477b0",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-so-a0-gf-a0-89.ucode",
        1737012,
        "fae8230ebd1426dfb7d5b5594fdd89e346af5144080659d010b8d2a2fd2f7d4a",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-so-a0-gf-a0.pnvm",
        55152,
        "78abe08cf33bc209b96a887c7e3db8855a1d9650edacf849c4fa0d4596bcfac5",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-ma-b0-gf-a0-89.ucode",
        1752976,
        "83c358a33c66bd41f753ee8e0e4fff5c9741694a397ac13a61e851e6bcf5dd6b",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-ma-b0-gf-a0.pnvm",
        55072,
        "65ccc7ed05c0ecb3ea0374b607ecacfdc693df4e5cbf825a4c91f71ce8fa9b7b",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-bz-b0-fm-c0-c106.ucode",
        2150968,
        "a0f8fb464c7203a18b28d966f0565835c8744f21ed9e53fc9a1ae9a33ed52cd3",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-bz-b0-fm-c0.pnvm",
        295356,
        "2da92f02418fbde8d8210eb582d9697faa222f8ee2da229e29b8a108ea5c4c5c",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-bz-b0-gf-a0-100.ucode",
        1837584,
        "9055e8a3605c59bf52122b171fe0888a2be3c0eaaab096cfdd4e71e441dcd429",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-bz-b0-gf-a0.pnvm",
        55208,
        "f9d1db89359af5426d4b912eddbccc29260c98991ea2b5be07154519198f3572",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-bz-b0-hr-b0-100.ucode",
        1584768,
        "e89e6aacde17f7d270a4c7772ef2981ee46fc74638bef1477af02820482c6de0",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-bz-b0-hr-b0.pnvm",
        1788,
        "9c6bfcd07d6e15711eb8e5e7aba83018999c2d65079fe38997641001c0a46eeb",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-gl-c0-fm-c0-c106.ucode",
        2134660,
        "39a016632105fb327ba45f084a9d7f3775f3d238c20830ec9825d1773affde4d",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-gl-c0-fm-c0.pnvm",
        295036,
        "f481e3b0403ca43a0a444b01c04fa4d1582868afcb026b1e697905f0039ccfa3",
    ),
    intel_wifi(
        "intel/iwlwifi/iwlwifi-sc-a0-fm-c0-c106.ucode",
        2226844,
        "7a4b428edf7dfc5ec1573bc1b8f98804b52e3a469aeec8187cae9aae66b583fd",
    ),
];
pub const MEDIATEK_WIFI: &[Recipe] = &[
    mediatek_wifi(
        "mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin",
        92192,
        "a276c06c2b772adb50b86639d33c82824ff4c21d617feb78caea74c040b873f6",
    ),
    mediatek_wifi(
        "mediatek/WIFI_RAM_CODE_MT7961_1.bin",
        792036,
        "b94217a951518a9c14095765f367bc5dd7698f2dc033941d6f18fc2ebd6a2ab9",
    ),
    mediatek_wifi(
        "mediatek/WIFI_MT7961_patch_mcu_1a_2_hdr.bin",
        100384,
        "a766c4e39815e554c80ce5b1596095ff283a60db93356679fecd6494f71cee23",
    ),
    mediatek_wifi(
        "mediatek/WIFI_RAM_CODE_MT7961_1a.bin",
        802808,
        "3edec74ffe341b917e7fa4ddb2b68851411f2416555f10619a5900fa4b141e6c",
    ),
    mediatek_wifi(
        "mediatek/WIFI_MT7902_patch_mcu_1_1_hdr.bin",
        119328,
        "d73ba9e982f781221a2b9f10c42031f20a9dce046929fc0d55c791a417efe30a",
    ),
    mediatek_wifi(
        "mediatek/WIFI_RAM_CODE_MT7902_1.bin",
        716944,
        "b5958ac72c71fb8405e080f52d378d02b484812b9f1010c8843727056bbfc998",
    ),
    mediatek_wifi(
        "mediatek/WIFI_MT7922_patch_mcu_1_1_hdr.bin",
        137632,
        "7fc9075d6d54b31e0539734614ca971fa52caf41b642a3000c8a4501591a4d98",
    ),
    mediatek_wifi(
        "mediatek/WIFI_RAM_CODE_MT7922_1.bin",
        1231252,
        "d100e5e04c324fc8da6302112d1e0b4fac952286447d2419eabcd8fb0a1f5b93",
    ),
    mediatek_wifi(
        "mediatek/mt7925/WIFI_MT7925_PATCH_MCU_1_1_hdr.bin",
        188192,
        "67ff85f1a39d1a100a51abd8e2a26edd2f198d7052514b6b8981948b231e5016",
    ),
    mediatek_wifi(
        "mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
        1390712,
        "329c0e27f780550789e4eba47452731b1723f69f9e67f525d0e50bf3cd2978ac",
    ),
];

pub const MEDIATEK_BLUETOOTH: &[Recipe] = &[
    mediatek_wifi(
        "mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin",
        533870,
        "7a440a0f7404c73a2f03d8cc0475ac9f7fdc931b494dce37705e7d578153dbae",
    ),
    mediatek_wifi(
        "mediatek/BT_RAM_CODE_MT7922_1_1_hdr.bin",
        517398,
        "299942dbec7d34af030670ea59f9f7b4fd5c64e738b9e0157d76f4dd3beb190f",
    ),
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: MT7925_BLUETOOTH_REVISION,
            member: "mediatek/mt7925/BT_RAM_CODE_MT7925_1_1_hdr.bin",
            length: 446831,
            sha256: "d6423564bc4ffbaa5c5252844942f77a6163f3b1ff22cb51d9adf829916f7b53",
        },
        license: &MT7925_BLUETOOTH_LICENSE,
        consumer: Consumer::Wifi,
    },
];

const REALTEK_WIFI_LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: WIFI_FIRMWARE_REVISION,
    member: "LICENSES/LICENCE.rtlwifi_firmware.txt",
    length: 2115,
    sha256: "a61351665b4f264f6c631364f85b907d8f8f41f8b369533ef4021765f9f3b62e",
};

/// The BCM4350's two brcmfmac images, one per chip revision range
/// (`stela_drivers::net::wifi::broadcom::Chip::firmware`). Experimental: the
/// BCM4350 FullMAC station (`stela_drivers::probe::native::broadcom_wifi`)
/// loads the one its chip revision names.
pub const BROADCOM_WIFI: &[Recipe] = &[
    wifi(
        "brcm/brcmfmac4350c2-pcie.bin",
        623304,
        "423c2373faf403ce39c822312f8f4810e63f5b67ea62bfd60552af119591b115",
        &BROADCOM_WIFI_LICENSE,
    ),
    wifi(
        "brcm/brcmfmac4350-pcie.bin",
        626140,
        "5691d1e0ceb70baf18efb7a0ec6cb84feb9edd2d0700c525b42930c4e7e4b845",
        &BROADCOM_WIFI_LICENSE,
    ),
];

pub const REALTEK_WIFI: &[Recipe] = &[
    wifi(
        "rtw88/rtw8822c_fw.bin",
        202600,
        "3deecb31210986d98cdbfb000391e08d602a6eee4ffc883969faa2b907ab03ba",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtw88/rtw8822c_wow_fw.bin",
        145224,
        "6717fc6ff426a74571ac4f04cd9698fb2f356012c05c58aa64cf21ceb6b958a2",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtw89/rtw8852b_fw-2.bin",
        1554594,
        "6ff6aeb56bb5b85cba333b755f8cc1dbfe9ff6e5b16e39f6ba01ce7f1eaa7714",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtw89/rtw8852c_fw-2.bin",
        2644326,
        "916e87d1470bce5400712f53d419ae68a0f44d858670c57e118d4f0b1d89c5b4",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtw88/rtw8821c_fw.bin",
        139472,
        "2ef409bc418549fcf294061dd0cae1fc22fd9da79b60524950b25de18732f3f0",
        &REALTEK_WIFI_LICENSE,
    ),
];

/// The Realtek USB Bluetooth driver's files at linux-firmware 59f9fc2,
/// under the rtlwifi notice: btrtl's `rtl8852cu_fw_v2.bin` and
/// `rtl8852cu_fw.bin` (btrtl.c:1196-1209, :1563-1565), the 8761BU's empty
/// config, which WHENCE links `rtl_bt/rtl8852cu_config.bin` and
/// `rtl8852bu_config.bin` to, then the 8761BU's, 8822B's and 8852BU's own.
pub const REALTEK_BLUETOOTH: &[Recipe] = &[
    wifi(
        "rtl_bt/rtl8852cu_fw_v2.bin",
        112953,
        "d1314df53b8f4282f9db57a727ba77c180bc6fd05bf2c306e960326a4ef48660",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtl_bt/rtl8852cu_fw.bin",
        113336,
        "9b8b27741a914c1cecc1ab9837194236890522101a57ba1898eb55f8d538dae0",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtl_bt/rtl8761bu_config.bin",
        6,
        "6c28a3f07c6a30ed208c4b64862a23f02b7d93543ea980edd24df16bab45095f",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtl_bt/rtl8761bu_fw.bin",
        44484,
        "1d7a9597349ad89344fa16c1913d3e39e9a12e966e417ca16871bc79bbe59edb",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtl_bt/rtl8822b_fw.bin",
        51176,
        "eecef2c3b2ff03c3a41292a93a25eca6f4ec38eb4a7491a3651b530be89a04fc",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtl_bt/rtl8822b_config.bin",
        14,
        "ea082136d5285655372e3805cd50d961bd7d42085c6fc1058a115a7e844df9c1",
        &REALTEK_WIFI_LICENSE,
    ),
    wifi(
        "rtl_bt/rtl8852bu_fw.bin",
        129733,
        "c2b0d34a4ff8a8ea136993f0dc4ba657522d84231b4094c2a53cda39afc91c57",
        &REALTEK_WIFI_LICENSE,
    ),
];

const REGULATORY_LICENSE: Artifact = Artifact {
    source: WIRELESS_REGDB,
    revision: WIRELESS_REGDB_REVISION,
    member: "LICENSE",
    length: 880,
    sha256: "678b0df753c86198fc496d1f1033429bbd57f101472132ee7eaaf9f5e0a7fae1",
};
/// The pinned version-20 database and its detached signature. Provisioning
/// integrity does not establish successful regulatory signature verification.
pub const REGULATORY: &[Recipe] = &[
    Recipe {
        image: Artifact {
            source: WIRELESS_REGDB,
            revision: WIRELESS_REGDB_REVISION,
            member: "regulatory.db",
            length: 6348,
            sha256: "7e236caecd939c8ec98be4870bf30422f28ffef2565a38aaaa2d9ddabd0c2641",
        },
        license: &REGULATORY_LICENSE,
        consumer: Consumer::Wifi,
    },
    Recipe {
        image: Artifact {
            source: WIRELESS_REGDB,
            revision: WIRELESS_REGDB_REVISION,
            member: "regulatory.db.p7s",
            length: 1085,
            sha256: "50332f0db09b8bcc719235ec4985c27377f2cc2f42abb7b5dcf951866c5a888a",
        },
        license: &REGULATORY_LICENSE,
        consumer: Consumer::Wifi,
    },
];

const GSP_LICENSE: Artifact = Artifact {
    source: LINUX_FIRMWARE,
    revision: GSP_REVISION,
    member: "LICENSES/LICENCE.nvidia",
    length: 6212,
    sha256: "bc5225a57f49c5249dcf238e4ae6437811677a2a8a7f579c3d839e058653ee44",
};

const fn gsp(member: &'static str, length: usize, sha256: &'static str) -> Recipe {
    Recipe {
        image: Artifact {
            source: LINUX_FIRMWARE,
            revision: GSP_REVISION,
            member,
            length,
            sha256,
        },
        license: &GSP_LICENSE,
        consumer: Consumer::Nouveau,
    }
}

/// An image of an [`NvidiaGsp`] release, under the notice of what it is
/// made from.
const fn nvidia_image(
    source: &'static str,
    revision: &'static str,
    member: &'static str,
    length: usize,
    sha256: &'static str,
    license: &'static Artifact,
) -> Recipe {
    Recipe {
        image: Artifact {
            source,
            revision,
            member,
            length,
            sha256,
        },
        license,
        consumer: Consumer::Nouveau,
    }
}

/// open-gpu-kernel-modules at its tag `570.211.01`.
const OPEN_GPU_570_211_01: &str = "498793d5e2a86c981b83c1bfb31f1f4a082d0f7b";

/// open-gpu-kernel-modules' `COPYING` at [`OPEN_GPU_570_211_01`]: its files
/// are MIT unless they say otherwise, and the generated `bindata` sources
/// the bootloader and GSP-FMC are built from say `SPDX-License-Identifier:
/// MIT`.
const OPEN_GPU_570_211_01_LICENSE: Artifact = Artifact {
    source: NVIDIA_OPEN_GPU,
    revision: OPEN_GPU_570_211_01,
    member: "COPYING",
    length: 19391,
    sha256: "d8e96d29bc323000e7ba56102d77c88226a7a3d0d94e2081cb4b071ae9de4a06",
};

/// The `LICENSE` of `NVIDIA-Linux-x86_64-570.211.01.run`, the NVIDIA Driver
/// License Agreement its GSP-RM image is under. It lies 1.2 GB into the
/// installer's single `zstd` frame, so the CLI carries this file's exact
/// bytes rather than downloading the installer for it.
pub const NVIDIA_DRIVER_570_211_01_LICENSE: Artifact = Artifact {
    source: NVIDIA_LINUX_DRIVER,
    revision: "570.211.01",
    member: "LICENSE",
    length: 22653,
    sha256: "c692fb14ad4f499c6aee1b9e144e6905148c420e6225b17cb2937366c1e507ad",
};

/// GeForce Blackwell's GSP-RM 570.211.01 (`gb202` directory).
pub const GB20X_570_211_01: NvidiaGsp = NvidiaGsp {
    bindata_chip: "GB202",
    bootloader_source: Artifact {
        source: NVIDIA_OPEN_GPU,
        revision: OPEN_GPU_570_211_01,
        member: "src/nvidia/generated/g_bindata_kgspGetBinArchiveGspRmBoot_GB202.c",
        length: 2_517_198,
        sha256: "b439c85d1fb4f6d1aba262008f28b824547998211314ec5bdc5cf712c7aadfa1",
    },
    fmc_source: Artifact {
        source: NVIDIA_OPEN_GPU,
        revision: OPEN_GPU_570_211_01,
        member: "src/nvidia/generated/g_bindata_kgspGetBinArchiveGspRmFmcGfwProdSigned_GB202.c",
        length: 1_254_981,
        sha256: "7cb11763c4c80f1e212624819a1ec9f4a97cd17c5f6ed3457cecc256586bf0c9",
    },
    // The stream starts after the installer's 164,426-byte script; its
    // first file, `firmware/gsp_ga10x.bin`, ends within 52,500,000 bytes.
    installer_prefix: Artifact {
        source: NVIDIA_LINUX_DRIVER,
        revision: "570.211.01",
        member: "NVIDIA-Linux-x86_64-570.211.01.run",
        length: 52_500_000,
        sha256: "3788bd873fb7298b3679e159c1a6824584be2552af45534caf290eec7f4674c0",
    },
    installer_offset: 164_426,
    installer_length: 376_192_072,
    images: [
        nvidia_image(
            NVIDIA_OPEN_GPU,
            OPEN_GPU_570_211_01,
            "nvidia/gb202/gsp/bootloader-570.211.01.bin",
            200812,
            "e5e505fb453bcd618a4966464aa601e97a1ced2b1d450cab5bcb69e4043dc7f2",
            &OPEN_GPU_570_211_01_LICENSE,
        ),
        nvidia_image(
            NVIDIA_OPEN_GPU,
            OPEN_GPU_570_211_01,
            "nvidia/gb202/gsp/fmc-570.211.01.bin",
            199820,
            "e0950cdd16fe7045adbce11543f5b6d13146fca89e78158a9ab07d28dcbe576a",
            &OPEN_GPU_570_211_01_LICENSE,
        ),
        nvidia_image(
            NVIDIA_LINUX_DRIVER,
            "570.211.01",
            "nvidia/gb202/gsp/gsp-570.211.01.bin",
            64116464,
            "3ce89a251900d0238d0593e4b9eb039c4571c6c54d09661fad7399f89e37d4bc",
            &NVIDIA_DRIVER_570_211_01_LICENSE,
        ),
    ],
};

/// The [`NvidiaGsp`] release `image` is one of, and which.
pub fn nvidia_gsp(image: &Artifact) -> Option<(&'static NvidiaGsp, NvidiaPart)> {
    GSP_RELEASES.iter().find_map(|row| {
        let GspOrigin::Nvidia(release) = row.origin else {
            return None;
        };
        let part = release
            .images
            .iter()
            .position(|recipe| recipe.image == *image)?;
        Some((
            release,
            [NvidiaPart::Bootloader, NvidiaPart::Fmc, NvidiaPart::Gsp][part],
        ))
    })
}

/// Every GSP-RM file nouveau loads: linux-firmware's for each family of a
/// [`GspOrigin::LinuxFirmware`] release, an [`NvidiaGsp`]'s images for the
/// others, and the unversioned ACR bootloader Turing's FWSEC path loads
/// beside them ([`ACR_BOOTLOADER`]).
pub const GSP: &[Recipe] = &[
    gsp(
        "nvidia/ad102/gsp/booter_load-570.144.bin",
        57720,
        "8b293e19b637c5e22c87a2428d1c71bb13e0904e8a88ac6b3c6c1f2679c6e37a",
    ),
    gsp(
        "nvidia/ad102/gsp/booter_unload-570.144.bin",
        41592,
        "975b85a14ded8e430d30f000c3c1afdd55c15dee04f35ff9dfd876acd7e67186",
    ),
    gsp(
        "nvidia/ad102/gsp/bootloader-570.144.bin",
        36972,
        "65ab2e6b6e0fca95365c4deac79a34582abcfeb15b6ae234138f22e7183118a8",
    ),
    gsp(
        "nvidia/ad102/gsp/scrubber-570.144.bin",
        8312,
        "c397358e5c4258dab070966589c7b172eb00771fd15d0bb74b8e22f327c1909b",
    ),
    gsp(
        "nvidia/ga100/gsp/booter_load-570.144.bin",
        60664,
        "46bafe32b2d1f59713fc8369b5e59e7267d7da4413ad6486aef69d50daa764cd",
    ),
    gsp(
        "nvidia/ga100/gsp/booter_unload-570.144.bin",
        40440,
        "33bea24690c3880a82b47b1a67cbd3cb48707d1c9c26a5db40df6e9682de4da6",
    ),
    gsp(
        "nvidia/ga100/gsp/bootloader-570.144.bin",
        4196,
        "e7670009c98791b8030953ab1d22ecdbf3e073744d928fa15f6267de4eceaad3",
    ),
    gsp(
        "nvidia/ga102/gsp/booter_load-570.144.bin",
        61304,
        "4497e3eff7e95c774b8a569d17b27c08c9650158d10b229d2be81cdcad9a085b",
    ),
    gsp(
        "nvidia/ga102/gsp/booter_unload-570.144.bin",
        41080,
        "8e63db5b78d7d3e349f20a2d11099c3d7109081393cb09ffc0a28133324ae009",
    ),
    gsp(
        "nvidia/ga102/gsp/bootloader-570.144.bin",
        24684,
        "82428f532240727e95bb3083fbaaba9b2cc7b937314323f2d546ce7245f27fad",
    ),
    gsp(
        "nvidia/ga102/gsp/gsp-570.144.bin",
        63571696,
        "a8c3ebeed280323aedb51c061f321e73379cce7a9ae643a33dd03915df027f7f",
    ),
    gsp(
        "nvidia/gb100/gsp/bootloader-570.144.bin",
        200812,
        "daebc2235c9756f2418c2116815a4bb94fc330506f5af60d883e4a740d397062",
    ),
    gsp(
        "nvidia/gb100/gsp/fmc-570.144.bin",
        198028,
        "bc7497c2d8116cceec2fe5638081d60b8f9c0e3dceb0b57dc93950c84909ce21",
    ),
    GB20X_570_211_01.images[0],
    GB20X_570_211_01.images[1],
    GB20X_570_211_01.images[2],
    gsp(
        "nvidia/gh100/gsp/bootloader-570.144.bin",
        168044,
        "2176e42f05729ac4dd93ed6cd1b4c6c5650b6aa79c115dfcd9f26a71c1d8d82e",
    ),
    gsp(
        "nvidia/gh100/gsp/fmc-570.144.bin",
        166600,
        "f3ce25f3897c860e4cdde183ebf09b254d94a5d8191d666c12afb33cc7121107",
    ),
    gsp(
        "nvidia/tu102/acr/bl.bin",
        1280,
        "01326cc997716bebb0eab9fe1f463fffa0ee586079e4ca0e5bb096ab6fcfedab",
    ),
    gsp(
        "nvidia/tu102/gsp/booter_load-570.144.bin",
        59272,
        "7bb181f544a942299bbf4642da6d9bb58bfed8459725094e2ace56647cd3ec8c",
    ),
    gsp(
        "nvidia/tu102/gsp/booter_unload-570.144.bin",
        39304,
        "5c7f1aa37d045cc20bb81584a830e8dfa4483f1cd63943de83a58c4be19a1782",
    ),
    gsp(
        "nvidia/tu102/gsp/bootloader-570.144.bin",
        4196,
        "12e987b636c2f00fa40f42fd95097515c0817b158119c584049a37faf38f8f96",
    ),
    gsp(
        "nvidia/tu102/gsp/gen_bootloader-570.144.bin",
        816,
        "b37776a511b4a00901e4e3ac568db917086d3bf439f85bc9b3e4adc7338a0aff",
    ),
    gsp(
        "nvidia/tu102/gsp/gsp-570.144.bin",
        28542040,
        "3052aee2872182a14d8d7c069e3a14fe4642405894b24692c4aca4101dfb1809",
    ),
    gsp(
        "nvidia/tu116/gsp/booter_load-570.144.bin",
        59016,
        "9bd01804b4b91d92904e7735b025e07a3c935bc6fb92e3833e85c297546025b9",
    ),
    gsp(
        "nvidia/tu116/gsp/booter_unload-570.144.bin",
        39048,
        "bf4a2b778722dde57850839bb9f7651ae29592ce85d6df4160d2d228ff430156",
    ),
];

/// amdgpu's files, in an image or a stick with the AMD port.
#[cfg(feature = "amdgpu-port")]
mod amdgpu;
#[cfg(feature = "amdgpu-port")]
pub use amdgpu::{
    AMDGPU, AmdGpu, DiscoveredIp, UNPUBLISHED as AMDGPU_UNPUBLISHED, amd_gpu_family,
    discovered_lacks, discovered_may_load, require_amdgpu, require_amdgpu_discovered,
};

/// xe's and i915's files, in an image or a stick with the Intel port.
#[cfg(any(feature = "xe-port", feature = "i915-port"))]
mod intel;
#[cfg(any(feature = "xe-port", feature = "i915-port"))]
pub use intel::{
    I915, I915_PLATFORMS, I915_TARGET, XE, XE_REVISION, i915_platform, intel_gpu_platform,
    intel_gsc, require_i915, require_xe,
};

/// Whether the driver starts without the file `request` names when it is
/// missing: some of xe's and i915's files ([`intel::optional`]). Other
/// drivers' files are all needed.
pub fn optional(request: &Request) -> bool {
    #[cfg(any(feature = "xe-port", feature = "i915-port"))]
    {
        intel::optional(request)
    }
    #[cfg(not(any(feature = "xe-port", feature = "i915-port")))]
    {
        let _ = request;
        false
    }
}

/// The chip whose `gsp` directory linux-firmware's `WHENCE` links `chip`'s to.
fn gsp_directory(chip: &str) -> Option<&'static str> {
    Some(match chip {
        "tu102" | "tu104" | "tu106" => "tu102",
        "tu116" | "tu117" => "tu116",
        "ga100" => "ga100",
        "ga102" | "ga103" | "ga104" | "ga106" | "ga107" => "ga102",
        "ad102" | "ad103" | "ad104" | "ad106" | "ad107" => "ad102",
        "gh100" => "gh100",
        "gb100" | "gb102" => "gb100",
        "gb202" | "gb203" | "gb205" | "gb206" | "gb207" => "gb202",
        _ => return None,
    })
}

/// The ACR bootloader nouveau loads beside the GSP-RM files, unversioned and
/// outside the `gsp` directory, as `nvkm_firmware_get(subdev, "acr/bl", 0)`
/// names it.
const ACR_BOOTLOADER: &str = "acr/bl.bin";

/// The chip whose `acr` directory linux-firmware's `WHENCE` links `chip`'s to.
///
/// Only Turing has one. A chip's VBIOS says which FWSEC image it carries, and
/// nouveau boots a v2 one (`nvkm_gsp_fwsec_v2`) with this separate bootloader,
/// where a v3 one (`nvkm_gsp_fwsec_v3`, Ampere and later) signs its own and
/// loads no second file. A Turing GPU whose stick lacks this file fails
/// `fwsec-sb` with `-ENOENT` and never boots its GSP. Both Turing `gsp`
/// directories hold the same bootloader byte for byte, so one file serves
/// every Turing chip, as `tu116`'s shared GSP-RM files do.
fn acr_directory(chip: &str) -> Option<&'static str> {
    matches!(gsp_directory(chip)?, "tu102" | "tu116").then_some("tu102")
}

/// The GSP-RM release nouveau asks for on the chips of a `gsp` directory
/// ([`gsp_directory`]): its firmware list names one release per family.
pub fn gsp_release(directory: &str) -> Option<&'static GspRelease> {
    GSP_RELEASES
        .iter()
        .find(|row| row.directories.contains(&directory))
}

/// nouveau's request for a chip's GSP-RM file, through `WHENCE`'s links: the
/// firmware itself runs on families of chips, and only the signed booters
/// differ between them. The ACR bootloader follows the same links.
fn select_gsp(request: &Request) -> Option<&'static Recipe> {
    if request.target.hardware != "nvidia" || request.target.revision != "linux-firmware" {
        return None;
    }
    let named = request.name.strip_prefix("nvidia/")?;
    if let Some(chip) = named
        .strip_suffix(ACR_BOOTLOADER)
        .and_then(|prefix| prefix.strip_suffix('/'))
    {
        let directory = acr_directory(chip)?;
        let member = format!("nvidia/{directory}/{ACR_BOOTLOADER}");
        return GSP.iter().find(|recipe| recipe.image.member == member);
    }
    let (chip, file) = named.split_once("/gsp/")?;
    let directory = gsp_directory(chip)?;
    let (kind, release) = file.strip_suffix(".bin")?.split_once('-')?;
    if release != gsp_release(directory)?.release {
        return None;
    }
    let owner = match (directory, kind) {
        ("tu116" | "ga100", "gen_bootloader" | "gsp") | ("tu116", "bootloader") => "tu102",
        ("ad102" | "gh100" | "gb100", "gsp") => "ga102",
        _ => directory,
    };
    let member = format!("nvidia/{owner}/gsp/{file}");
    GSP.iter().find(|recipe| recipe.image.member == member)
}

/// The chip of an NVIDIA GPU with PCI device ID `device`, named as nouveau
/// names chips, by the ranges NVIDIA gives each chip's products. nouveau reads
/// the real chip from the GPU at boot and names any file a wrong answer left
/// out.
pub fn nvidia_chip(device: u16) -> Option<&'static str> {
    Some(match device {
        0x1e00..=0x1e7f => "tu102",
        0x1e80..=0x1eff => "tu104",
        0x1f00..=0x1f7f => "tu106",
        0x1f80..=0x1fff => "tu117",
        0x2180..=0x21ff => "tu116",
        0x2200..=0x223f => "ga102",
        0x2400..=0x247f => "ga103",
        0x2480..=0x24ff => "ga104",
        0x2500..=0x257f => "ga106",
        0x2580..=0x25ff => "ga107",
        0x2680..=0x26ff => "ad102",
        0x2700..=0x277f => "ad103",
        0x2780..=0x27ff => "ad104",
        0x2800..=0x287f => "ad106",
        0x2880..=0x28ff => "ad107",
        0x2b80..=0x2bff => "gb202",
        0x2c00..=0x2cff => "gb203",
        0x2d00..=0x2d7f => "gb206",
        0x2d80..=0x2dff => "gb207",
        0x2f00..=0x2f7f => "gb205",
        _ => return None,
    })
}

/// Requires the GSP-RM files nouveau asks for on `chip`, named as it names
/// chips: `tu104`, `ga104`, `ad104`. A Turing chip also takes the ACR
/// bootloader its FWSEC v2 image boots with ([`acr_directory`]).
pub fn require_gsp(inventory: &mut Inventory, chip: &str) -> Result<(), Error> {
    let target = Target {
        driver: "nouveau",
        hardware: "nvidia",
        revision: "linux-firmware",
        board: None,
    };
    let release = gsp_directory(chip)
        .and_then(gsp_release)
        .ok_or_else(|| Error(format!("{chip} is no chip nouveau runs GSP-RM on")))?
        .release;
    let mut found = false;
    for kind in GSP_KINDS {
        let name = format!("nvidia/{chip}/gsp/{kind}-{release}.bin");
        let request = Requirement {
            name: &name,
            target,
            minimum_bytes: 1,
        };
        if select_gsp(&Request::from(request)).is_some() {
            inventory.observe(request)?;
            found = true;
        }
    }
    // Not a GSP-RM release file, so it neither follows `GSP_KINDS` nor proves
    // on its own that nouveau runs GSP-RM on the chip.
    let acr = format!("nvidia/{chip}/{ACR_BOOTLOADER}");
    let request = Requirement {
        name: &acr,
        target,
        minimum_bytes: 1,
    };
    if select_gsp(&Request::from(request)).is_some() {
        inventory.observe(request)?;
    }
    if found {
        Ok(())
    } else {
        Err(Error(format!("{chip} is no chip nouveau runs GSP-RM on")))
    }
}

/// Requires what a Wi-Fi adapter with these PCI IDs loads, under the binding
/// its driver takes when the USB has none for the observed adapter:
/// - a MediaTek chip's two images under the chip's binding
///   (`stela_drivers::net::wifi::mediatek::identity::Chip::target`);
/// - an RTL8822C's image under the chip's binding
///   (`stela_drivers::net::wifi::realtek::identity::Profile::chip_target`);
/// - every image and PNVM an Intel device can select by its MAC, radio and
///   steps, which only a boot reads, under the device's binding
///   (`stela_drivers::net::wifi::intel::identity::device_images`, which this
///   table mirrors).
///
/// Returns whether the adapter is one whose files are now required.
pub fn require_wifi(inventory: &mut Inventory, vendor: u16, device: u16) -> Result<bool, Error> {
    let intel;
    let (driver, hardware, names): (_, &str, &[&str]) = match (vendor, device) {
        (0x14c3, 0x7961 | 0x0608) => (
            "wifi-mt792x",
            "pci:14c3:7961",
            &[
                "mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin",
                "mediatek/WIFI_RAM_CODE_MT7961_1.bin",
            ],
        ),
        (0x14e4, 0x43a3) => (
            "broadcom-wifi",
            "pci:14e4:43a3",
            &["brcm/brcmfmac4350c2-pcie.bin", "brcm/brcmfmac4350-pcie.bin"],
        ),
        (0x14c3, 0x7920) => (
            "wifi-mt792x",
            "pci:14c3:7920",
            &[
                "mediatek/WIFI_MT7961_patch_mcu_1a_2_hdr.bin",
                "mediatek/WIFI_RAM_CODE_MT7961_1a.bin",
            ],
        ),
        (0x14c3, 0x7902) => (
            "wifi-mt792x",
            "pci:14c3:7902",
            &[
                "mediatek/WIFI_MT7902_patch_mcu_1_1_hdr.bin",
                "mediatek/WIFI_RAM_CODE_MT7902_1.bin",
            ],
        ),
        (0x14c3, 0x7922 | 0x0616) | (0x0b48, 0x7922) => (
            "wifi-mt792x",
            "pci:14c3:7922",
            &[
                "mediatek/WIFI_MT7922_patch_mcu_1_1_hdr.bin",
                "mediatek/WIFI_RAM_CODE_MT7922_1.bin",
            ],
        ),
        (0x14c3, 0x7925 | 0x0717) => (
            "wifi-mt792x",
            "pci:14c3:7925",
            &[
                "mediatek/mt7925/WIFI_MT7925_PATCH_MCU_1_1_hdr.bin",
                "mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
            ],
        ),
        // `rtw_8822ce_id_table`.
        (0x10ec, 0xc822 | 0xc82f) => ("realtek-wifi", "pci:10ec:c822", &["rtw88/rtw8822c_fw.bin"]),
        // `rtw_8821ce_id_table`.
        (0x10ec, 0xb821 | 0xc821) => ("realtek-wifi", "pci:10ec:c821", &["rtw88/rtw8821c_fw.bin"]),
        (0x8086, _) if !intel_wifi_images(device).is_empty() => {
            intel = format!("pci:8086:{device:04x}");
            ("wifi-intel", &intel, intel_wifi_images(device))
        }
        _ => return Ok(false),
    };
    for &name in names {
        inventory.observe(Requirement {
            name,
            target: Target {
                driver,
                hardware,
                revision: "linux-firmware",
                board: None,
            },
            minimum_bytes: 1,
        })?;
    }
    Ok(true)
}

/// What the Intel driver can name for the PCI device `device`
/// (`stela_drivers::net::wifi::intel::identity::device_images`), by the
/// family its `iwl_hw_card_ids` entry names. `iwlwifi-ma-b0-hr-b0-89.ucode`
/// has no recipe, so an MA MAC with an HR radio needs the observed inventory.
fn intel_wifi_images(device: u16) -> &'static [&'static str] {
    match device {
        // Wireless-AC 3165.
        0x3165 | 0x3166 => &["iwlwifi-7265D-29.ucode"],
        // AX200.
        0x2723 => &["iwlwifi-cc-a0-77.ucode"],
        // AX210.
        0x2725 => &["iwlwifi-ty-a0-gf-a0-89.ucode", "iwlwifi-ty-a0-gf-a0.pnvm"],
        // BE200.
        0x272b => &["iwlwifi-gl-c0-fm-c0-c106.ucode", "iwlwifi-gl-c0-fm-c0.pnvm"],
        // Qu and QuZ MACs.
        0x02f0 | 0x06f0 | 0x34f0 | 0x3df0 | 0x4df0 | 0x43f0 | 0xa0f0 => &[
            "iwlwifi-Qu-b0-hr-b0-77.ucode",
            "iwlwifi-Qu-c0-hr-b0-77.ucode",
            "iwlwifi-QuZ-a0-hr-b0-77.ucode",
            "iwlwifi-Qu-b0-jf-b0-77.ucode",
            "iwlwifi-Qu-c0-jf-b0-77.ucode",
            "iwlwifi-QuZ-a0-jf-b0-77.ucode",
        ],
        // So and Ma MACs.
        0x7af0 | 0x7f70 | 0x51f0 | 0x54f0 | 0x7a70 | 0x51f1 | 0x2729 | 0x7e40 => &[
            "iwlwifi-so-a0-hr-b0-89.ucode",
            "iwlwifi-so-a0-jf-b0-77.ucode",
            "iwlwifi-so-a0-gf-a0-89.ucode",
            "iwlwifi-so-a0-gf-a0.pnvm",
            "iwlwifi-ma-b0-gf-a0-89.ucode",
            "iwlwifi-ma-b0-gf-a0.pnvm",
        ],
        // Bz MACs, with a Wi-Fi 7, AX211 or AX201 radio.
        0xa840 | 0x7740 | 0x4d40 => &[
            "iwlwifi-bz-b0-fm-c0-c106.ucode",
            "iwlwifi-bz-b0-fm-c0.pnvm",
            "iwlwifi-bz-b0-gf-a0-100.ucode",
            "iwlwifi-bz-b0-gf-a0.pnvm",
            "iwlwifi-bz-b0-hr-b0-100.ucode",
            "iwlwifi-bz-b0-hr-b0.pnvm",
        ],
        // Sc MACs.
        0xe440 | 0xe340 | 0xd340 | 0x6e70 | 0xd240 => &["iwlwifi-sc-a0-fm-c0-c106.ucode"],
        _ => &[],
    }
}

/// Requires the regulatory database, without which no Wi-Fi adapter scans
/// (`stela_drivers::net::wifi::regulatory::database::REQUIREMENT`).
pub fn require_regulatory(inventory: &mut Inventory) -> Result<(), Error> {
    inventory.observe(Requirement {
        name: "regulatory.db",
        target: Target {
            driver: "wifi-regulatory",
            hardware: "wireless-regdb",
            revision: "v20",
            board: None,
        },
        minimum_bytes: 8,
    })
}

/// The drivers' request for the version-20 database
/// (`stela_drivers::net::wifi::regulatory::database::REQUIREMENT`).
fn select_regulatory(request: &Request) -> Option<&'static Recipe> {
    if request.target.hardware != "wireless-regdb" || request.target.revision != "v20" {
        return None;
    }
    REGULATORY
        .iter()
        .find(|recipe| recipe.image.member == request.name)
}

fn select_intel_wifi(request: &Request) -> Option<&'static Recipe> {
    if !request.target.hardware.starts_with("pci:8086:") {
        return None;
    }
    INTEL_WIFI.iter().find(|recipe| {
        recipe.image.member.strip_prefix("intel/iwlwifi/") == Some(request.name.as_str())
    })
}

fn select_mediatek_wifi(request: &Request) -> Option<&'static Recipe> {
    if !request.target.hardware.starts_with("pci:14c3:") {
        return None;
    }
    MEDIATEK_WIFI
        .iter()
        .find(|recipe| recipe.image.member == request.name)
}

/// The Broadcom FullMAC driver's request: one of its chip's images under
/// the chip's binding (`stela_drivers::net::wifi::broadcom`).
fn select_broadcom_wifi(request: &Request) -> Option<&'static Recipe> {
    if request.target.hardware != "pci:14e4:43a3" || request.target.revision != "linux-firmware" {
        return None;
    }
    BROADCOM_WIFI
        .iter()
        .find(|recipe| recipe.image.member == request.name)
}

/// The MediaTek USB Bluetooth driver's request: the image its live device,
/// ROM and flavor registers select (`mediatek::identity::Identity::select`).
fn select_mediatek_bluetooth(request: &Request) -> Option<&'static Recipe> {
    let usb: Vec<_> = request.target.hardware.split(':').collect();
    if usb.len() != 4 || usb[0] != "usb" || !usb[1..].iter().all(|f| hex_field(f, 4)) {
        return None;
    }
    let mut fields = request
        .target
        .revision
        .strip_prefix("mt79xx-v1:")?
        .split(':');
    let mut register = |prefix: &str| {
        fields
            .next()?
            .strip_prefix(prefix)
            .filter(|value| hex_field(value, 8))
            .and_then(|value| u32::from_str_radix(value, 16).ok())
    };
    let legacy = register("legacy-")?;
    let device = register("device-")?;
    let firmware = register("firmware-")?;
    let flavor = register("flavor-")?;
    if fields.next().is_some() || legacy == 0x7663 {
        return None;
    }
    let member = match (device, firmware & 0xff) {
        (0x7961, 1) if flavor & 0x80 == 0 => "mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin",
        (0x7922, 0) => "mediatek/BT_RAM_CODE_MT7922_1_1_hdr.bin",
        (0x7925, 0) => "mediatek/mt7925/BT_RAM_CODE_MT7925_1_1_hdr.bin",
        _ => return None,
    };
    (request.name == member)
        .then(|| {
            MEDIATEK_BLUETOOTH
                .iter()
                .find(|recipe| recipe.image.member == member)
        })
        .flatten()
}

/// The Realtek USB Bluetooth driver's request
/// (`stela_drivers::usb::bluetooth::realtek::Identity`): its USB label, and
/// a revision label whose stock-ROM readings name the chip, as the driver
/// requires them of each chip (btrtl's `ic_id_table`): HCI and LMP versions,
/// key 0, and the files btrtl asks for, `_v2.bin` and the RTL8852BU's under
/// the EPATCH v2 driver and every other under the v1 driver. A config the
/// WHENCE links binds the file it is linked to. The driver selects the
/// ROM's patch from the file itself.
fn select_realtek_bluetooth(request: &Request) -> Option<&'static Recipe> {
    let usb: Vec<_> = request.target.hardware.split(':').collect();
    if usb.len() != 4 || usb[0] != "usb" || !usb[1..].iter().all(|f| hex_field(f, 4)) {
        return None;
    }
    let container = match request.target.driver.as_str() {
        "realtek-bluetooth-usb-epatch-v1" => "epatch-v1",
        "realtek-bluetooth-usb-epatch-v2" => "epatch-v2",
        _ => return None,
    };
    let fields: Vec<_> = request.target.revision.split(':').collect();
    let [label, hci, lmp, manufacturer, register, rom, security] = fields[..] else {
        return None;
    };
    let (version, chip) = lmp.strip_prefix("lmp-")?.split_once('-')?;
    let rom = rom.strip_prefix("rom-").filter(|rom| hex_field(rom, 2));
    let key = security
        .strip_prefix("security-00-")
        .filter(|second| hex_field(second, 2));
    // btrtl acts on the RTL_CHIP_SUBVER register only when it reads 0x8822
    // (btrtl.c:1089-1108), when a revision follows it and 0x000e is an
    // 8822E; otherwise Read Local Version names the chip. An RTL8852CE
    // combo reads 0xbeef there.
    let (subversion, chip_revision) = register.strip_prefix("register-")?.split_once('-')?;
    let register = hex_field(subversion, 4)
        && if subversion == "8822" {
            hex_field(chip_revision, 4) && chip_revision != "000e"
        } else {
            chip_revision == "none"
        };
    if label != container
        || manufacturer != "manufacturer-005d"
        || !register
        || !hex_field(version, 2)
        || rom.is_none()
        || key.is_none()
    {
        return None;
    }
    let name = request.name.strip_prefix("rtl_bt/")?;
    let member = match (hci, chip, container, name) {
        ("hci-0c-000c", "8852", "epatch-v2", "rtl8852cu_fw_v2.bin") => "rtl_bt/rtl8852cu_fw_v2.bin",
        ("hci-0c-000c", "8852", "epatch-v1", "rtl8852cu_fw.bin") => "rtl_bt/rtl8852cu_fw.bin",
        ("hci-0b-000b", "8852", "epatch-v2", "rtl8852bu_fw.bin") => "rtl_bt/rtl8852bu_fw.bin",
        ("hci-0a-000b", "8761", "epatch-v1", "rtl8761bu_fw.bin") => "rtl_bt/rtl8761bu_fw.bin",
        ("hci-07-000b", "8822", "epatch-v1", "rtl8822b_fw.bin") => "rtl_bt/rtl8822b_fw.bin",
        ("hci-07-000b", "8822", "epatch-v1", "rtl8822b_config.bin") => "rtl_bt/rtl8822b_config.bin",
        ("hci-0c-000c", "8852", _, "rtl8852cu_config.bin")
        | ("hci-0b-000b", "8852", "epatch-v2", "rtl8852bu_config.bin")
        | ("hci-0a-000b", "8761", "epatch-v1", "rtl8761bu_config.bin") => {
            "rtl_bt/rtl8761bu_config.bin"
        }
        _ => return None,
    };
    REALTEK_BLUETOOTH
        .iter()
        .find(|recipe| recipe.image.member == member)
}

/// Bind each original PCI/SYS_CFG1 request to its own chip's pinned image.
/// Provisioning preserves observations; it grants no native radio admission.
fn select_realtek_wifi(request: &Request) -> Option<&'static Recipe> {
    // The RTL8822C chip's binding, which setup writes from PCI IDs alone
    // (`identity::Profile::chip_target`).
    if request.target.hardware == "pci:10ec:c822" && request.target.revision == "linux-firmware" {
        return REALTEK_WIFI.iter().find(|recipe| {
            recipe.image.member == request.name
                && matches!(
                    request.name.as_str(),
                    "rtw88/rtw8822c_fw.bin" | "rtw88/rtw8822c_wow_fw.bin"
                )
        });
    }
    // The RTL8852C chip's binding (`identity::Profile::chip_target`): the one
    // container rtw89 names for it.
    if request.target.hardware == "pci:10ec:c852" && request.target.revision == "linux-firmware" {
        return REALTEK_WIFI.iter().find(|recipe| {
            recipe.image.member == request.name && request.name == "rtw89/rtw8852c_fw-2.bin"
        });
    }
    // The RTL8821C chip's binding, likewise.
    if request.target.hardware == "pci:10ec:c821" && request.target.revision == "linux-firmware" {
        return REALTEK_WIFI.iter().find(|recipe| {
            recipe.image.member == request.name && request.name == "rtw88/rtw8821c_fw.bin"
        });
    }
    let pci: Vec<_> = request.target.hardware.split(':').collect();
    if pci.len() != 8
        || pci[0] != "pci"
        || pci[1] != "10ec"
        || pci[3] != "subsys"
        || !hex_field(pci[4], 4)
        || !hex_field(pci[5], 4)
        || pci[6] != "rev"
        || !hex_field(pci[7], 2)
    {
        return None;
    }
    let (syscfg, cut) = request
        .target
        .revision
        .strip_prefix("syscfg1-")?
        .split_once(":cut-")?;
    if !hex_field(syscfg, 8) || !hex_field(cut, 2) {
        return None;
    }
    let syscfg = u32::from_str_radix(syscfg, 16).ok()?;
    let cut = u32::from_str_radix(cut, 16).ok()?;
    // Both original drivers read SYS_CFG1[15:12]; RTL8852B has no RTL8852A
    // cut correction. The raw word remains attached to the selected resource.
    if syscfg == u32::MAX || (syscfg >> 12) & 15 != cut {
        return None;
    }
    let chip_matches = match pci[2] {
        "c822" | "c82f" => {
            // Only rtw88 interprets BIT_RTL_ID as test silicon here.
            syscfg & (1 << 23) == 0
                && matches!(
                    request.name.as_str(),
                    "rtw88/rtw8822c_fw.bin" | "rtw88/rtw8822c_wow_fw.bin"
                )
        }
        "b821" | "c821" => syscfg & (1 << 23) == 0 && request.name == "rtw88/rtw8821c_fw.bin",
        "b852" | "b85b" => {
            // Return the exact requested container at every observed cut.
            // Original rtw89 owns suit selection and its failure semantics;
            // resource lookup must not turn a later suit failure into a
            // different early file-format fallback.
            request.name == "rtw89/rtw8852b_fw-2.bin"
        }
        // The one container `rtw89_8852ce_info` names; the driver parses it.
        "c852" => request.name == "rtw89/rtw8852c_fw-2.bin",
        _ => false,
    };
    if !chip_matches {
        return None;
    }
    REALTEK_WIFI
        .iter()
        .find(|recipe| recipe.image.member == request.name)
}

fn hex_field(value: &str, digits: usize) -> bool {
    value.len() == digits
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn select_realtek(request: &Request) -> Option<&'static Recipe> {
    let device = request
        .target
        .hardware
        .strip_prefix("10ec:")
        .filter(|s| hex_field(s, 4))
        .and_then(|s| u16::from_str_radix(s, 16).ok())?;
    if !REALTEK_PCI_DEVICES.contains(&device) {
        return None;
    }
    let label = request.target.revision.strip_prefix("xid-")?;
    let (primary, extended) = match label.split_once("-ext-") {
        Some((primary, raw)) => (primary, Some(raw)),
        None => (label, None),
    };
    let xid = Some(primary)
        .filter(|s| hex_field(s, 3))
        .and_then(|s| u16::from_str_radix(s, 16).ok())
        .filter(|xid| xid & !0xfcf == 0)?;
    let recipe = match extended {
        None => REALTEK.iter().find(|recipe| matches!(recipe.consumer, Consumer::Realtek { mask, value } if xid & mask == value)),
        Some(raw) => {
            let raw = Some(raw)
                .filter(|s| hex_field(s, 8))
                .and_then(|s| u32::from_str_radix(s, 16).ok())?;
            (xid & 0x7cf == 0x7c8 && raw & 0x7fff_ffff == 0)
                .then(|| {
                    REALTEK
                        .iter()
                        .find(|recipe| matches!(recipe.consumer, Consumer::RealtekExtended))
                })
                .flatten()
        }
    };
    recipe.filter(|recipe| recipe.image.member == request.name)
}

/// The r8152 driver's request: its USB adapter's IDs and the TCR version
/// that names the file.
fn select_realtek_usb(request: &Request) -> Option<&'static Recipe> {
    let usb: Vec<_> = request.target.hardware.split(':').collect();
    if usb.len() != 4 || usb[0] != "usb" || !usb[1..].iter().all(|f| hex_field(f, 4)) {
        return None;
    }
    let version = request
        .target
        .revision
        .strip_prefix("tcr-")
        .filter(|s| hex_field(s, 4))
        .and_then(|s| u16::from_str_radix(s, 16).ok())?;
    REALTEK_USB.iter().find(|recipe| {
        recipe.image.member == request.name
            && matches!(recipe.consumer, Consumer::RealtekUsb { versions } if versions.contains(&version))
    })
}

fn select_intel_rsa(request: &Request) -> Option<&'static Recipe> {
    let usb: Vec<_> = request.target.hardware.split(':').collect();
    if usb.len() != 4
        || usb[0] != "usb"
        || usb[1] != "8087"
        || !matches!(usb[2], "0a2b" | "0aaa" | "0025" | "0026" | "0029")
        || !hex_field(usb[3], 4)
    {
        return None;
    }
    // The boot loader's variant, hardware revision and firmware revision
    // name the file, as btintel names it for variants 0x11-0x14
    // (`ibt-<variant>-<hardware>-<firmware>`, decimal), and the device
    // revision for 0x0b and 0x0c (`ibt-<variant>-<device>`); only a pinned
    // file answers. Keep every other exact boot-loader field verbatim in
    // the manifest.
    let fields: Vec<_> = request.target.revision.split(':').collect();
    if fields.len() != 11 || fields[0] != "37" {
        return None;
    }
    let [variant, hardware, firmware] = [fields[1], fields[2], fields[3]].map(|field| {
        hex_field(field, 2)
            .then(|| u8::from_str_radix(field, 16).ok())
            .flatten()
    });
    let (Some(variant), Some(hardware), Some(firmware)) = (variant, hardware, firmware) else {
        return None;
    };
    let stem = match variant {
        // The 8260 and 8265: the boot parameters' device revision.
        0x0b | 0x0c => {
            let device = fields[4]
                .strip_prefix("dev-")
                .filter(|field| hex_field(field, 4))?;
            let device = u16::from_str_radix(device, 16).ok()?;
            format!("intel/ibt-{variant}-{device}")
        }
        0x11..=0x14 => format!("intel/ibt-{variant}-{hardware}-{firmware}"),
        _ => return None,
    };
    let suffix = request.name.strip_prefix(stem.as_str())?;
    if !matches!(suffix, ".sfi" | ".ddc") {
        return None;
    }
    for (field, (prefix, count, digits)) in fields[4..].iter().zip([
        ("dev-", 1, 4),
        ("otp-", 3, 2),
        ("key-", 2, 2),
        ("locks-", 3, 2),
        ("min-", 3, 2),
        ("loader-", 4, 2),
        ("unlock-", 1, 2),
    ]) {
        let parts: Vec<_> = field.strip_prefix(prefix)?.split('-').collect();
        if parts.len() != count || parts.iter().any(|part| !hex_field(part, digits)) {
            return None;
        }
    }
    // linux-firmware's WHENCE links the AX201's other loader names to
    // ibt-19-0-4, as Linux loads them.
    let member = match stem.as_str() {
        "intel/ibt-19-0-0" | "intel/ibt-19-0-1" | "intel/ibt-19-0-3" | "intel/ibt-19-16-4"
        | "intel/ibt-19-32-0" | "intel/ibt-19-32-1" | "intel/ibt-19-32-4"
        | "intel/ibt-19-240-1" | "intel/ibt-19-240-4" => format!("intel/ibt-19-0-4{suffix}"),
        _ => request.name.clone(),
    };
    INTEL_RSA.iter().find(|recipe| {
        recipe.image.member == member && matches!(recipe.consumer, Consumer::IntelRsa)
    })
}

/// A legacy ROM's patch: the file its version names, as
/// `btintel_legacy_rom_get_fw` names it, or its variant's default.
fn select_intel_rom(request: &Request) -> Option<&'static Recipe> {
    let release = request.target.hardware.strip_prefix("usb:8087:0a2a:")?;
    if !hex_field(release, 4) {
        return None;
    }
    let version = request.target.revision.strip_prefix("37:08:")?;
    let (hardware, firmware) = version.split_once(":fw-")?;
    let fields: Vec<_> = core::iter::once(hardware)
        .chain(firmware.split('-'))
        .map(|field| {
            hex_field(field, 2)
                .then(|| u8::from_str_radix(field, 16).ok())
                .flatten()
        })
        .collect::<Option<_>>()?;
    let [hardware, variant, revision, number, week, year] = fields[..] else {
        return None;
    };
    let exact = format!(
        "intel/ibt-hw-37.8.{hardware:x}-fw-{variant:x}.{revision:x}.{number:x}.{week:x}.{year:x}.bseq"
    );
    if request.name != exact && request.name != "intel/ibt-hw-37.8.bseq" {
        return None;
    }
    INTEL_ROM.iter().find(|recipe| {
        recipe.image.member == request.name && matches!(recipe.consumer, Consumer::IntelRom)
    })
}

fn select_intel_tlv(request: &Request) -> Option<&'static Recipe> {
    let usb: Vec<_> = request.target.hardware.split(':').collect();
    if usb.len() != 4
        || usb[0] != "usb"
        || usb[1] != "8087"
        || !matches!(
            usb[2],
            // The AX201's ID answers TLV on newer platforms, as btusb's
            // combined setup reads it.
            "0026" | "0032" | "0033" | "0035" | "0036" | "0037" | "0038" | "0039" | "0040"
        )
        || !hex_field(usb[3], 4)
    {
        return None;
    }
    let digest = request.target.revision.strip_prefix("tlv-v1:sha256:")?;
    if !hex_field(digest, 64) {
        return None;
    }
    // linux-firmware's WHENCE (at WIFI_FIRMWARE_REVISION) links these names
    // to ibt-1040-0041 and ibt-0040-0041, as Linux loads them: the AX201
    // and AX203 CNVi radios' other CNVr steppings (4150, 1050) on Alder
    // Lake, Raptor Lake and Comet Lake, which tyas0677's i5-12500
    // (ibt-1040-1050), twelar's MSI GF63 and florentinity_'s Lenovo V15 G5
    // (ibt-0040-4150) asked for on 0.6.6 and 0.6.7 with no file.
    let member = match request.name.as_str() {
        "intel/ibt-1040-4150.sfi" | "intel/ibt-1040-1050.sfi" => "intel/ibt-1040-0041.sfi",
        "intel/ibt-1040-4150.ddc" | "intel/ibt-1040-1050.ddc" => "intel/ibt-1040-0041.ddc",
        "intel/ibt-0040-4150.sfi" | "intel/ibt-0040-1050.sfi" => "intel/ibt-0040-0041.sfi",
        "intel/ibt-0040-4150.ddc" | "intel/ibt-0040-1050.ddc" => "intel/ibt-0040-0041.ddc",
        name => name,
    };
    INTEL_TLV.iter().find(|recipe| {
        recipe.image.member == member && matches!(recipe.consumer, Consumer::IntelTlv)
    })
}

/// The pinned recipe for `request`'s exact name and target, if any.
/// Board-specific requests and resources boot reads itself have none.
pub fn recipe(request: &Request) -> Option<&'static Recipe> {
    if request.target.board.is_some() || read_by_boot(&request.view().target) {
        return None;
    }
    match request.target.driver.as_str() {
        "realtek" => select_realtek(request),
        "usb-rtl815x" => select_realtek_usb(request),
        "intel-bluetooth-usb-rsa" => select_intel_rsa(request),
        "intel-bluetooth-usb-tlv" => select_intel_tlv(request),
        "intel-bluetooth-usb-rom" => select_intel_rom(request),
        "wifi-regulatory" => select_regulatory(request),
        "wifi-intel" => select_intel_wifi(request),
        "wifi-mt792x" => select_mediatek_wifi(request),
        "broadcom-wifi" => select_broadcom_wifi(request),
        "mediatek-bluetooth-usb-mt79xx-v1" => select_mediatek_bluetooth(request),
        "realtek-bluetooth-usb-epatch-v1" | "realtek-bluetooth-usb-epatch-v2" => {
            select_realtek_bluetooth(request)
        }
        "realtek-wifi" => select_realtek_wifi(request),
        "nouveau" => select_gsp(request),
        #[cfg(any(feature = "xe-port", feature = "i915-port"))]
        "xe" => intel::select_xe(request),
        #[cfg(any(feature = "xe-port", feature = "i915-port"))]
        "i915" => intel::select_i915(request),
        #[cfg(feature = "amdgpu-port")]
        "amdgpu" => amdgpu::select(request),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct Selection {
    pub request: Request,
    pub recipe: &'static Recipe,
}

pub struct Plan {
    selections: Vec<Selection>,
}

impl Plan {
    pub fn selections(&self) -> &[Selection] {
        &self.selections
    }
    pub fn select(inventory: &Inventory) -> Result<Self, Error> {
        let mut selections = Vec::with_capacity(inventory.requests().len());
        let mut total = 0usize;
        for request in inventory.requests() {
            if request.target.board.is_some() {
                return Err(fail(
                    "no pinned recipe for the exact observed host firmware target",
                ));
            }
            // Boot reads these from the PC's firmware itself; nothing
            // downloaded stands in for them.
            if read_by_boot(&request.view().target) {
                continue;
            }
            let recipe = recipe(request).ok_or_else(|| {
                fail("no pinned recipe for the exact observed firmware driver/hardware/revision/name")
            })?;
            if request.minimum_bytes > recipe.image.length {
                return Err(fail(
                    "pinned firmware is shorter than the driver's requirement",
                ));
            }
            total = total
                .checked_add(recipe.image.length)
                .filter(|n| *n <= MAX_TOTAL_BYTES)
                .ok_or_else(|| fail("planned host firmware exceeds its budget"))?;
            selections.push(Selection {
                request: request.clone(),
                recipe,
            });
        }
        Ok(Self { selections })
    }

    /// Exact immutable artifacts to fetch. A shared license is fetched once.
    pub fn artifacts(&self) -> Vec<&'static Artifact> {
        let mut artifacts = Vec::new();
        for selection in &self.selections {
            for artifact in [&selection.recipe.image, selection.recipe.license] {
                if !artifacts.contains(&artifact) {
                    artifacts.push(artifact);
                }
            }
        }
        artifacts
    }

    /// Fetch/validate every pinned artifact before constructing anything that
    /// can be published. The caller owns transport/cache policy; no alternate
    /// source, member, target or firmware revision is tried on failure.
    #[cfg(feature = "std")]
    pub fn package(
        &self,
        mut fetch: impl FnMut(&Artifact) -> Result<Vec<u8>, Error>,
    ) -> Result<super::Package, Error> {
        let artifacts = self.artifacts();
        let fetched = artifacts
            .iter()
            .map(|artifact| {
                let bytes = fetch(artifact)?;
                artifact.verify(&bytes)?;
                Ok(bytes)
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let bytes_for = |artifact: &Artifact| -> &[u8] {
            &fetched[artifacts
                .iter()
                .position(|candidate| **candidate == *artifact)
                .expect("planned artifact")]
        };
        let mut files = Vec::with_capacity(self.selections.len());
        let images = self.selections.iter().enumerate().map(|(index, selection)| {
            let image = selection.recipe.image;
            files.push(bytes_for(&image).to_vec());
            serde_json::json!({"name":selection.request.name,"path":format!("{index}.bin"),
                "target":selection.request.target,"length":image.length,"sha256":image.sha256,
                "provenance":{"source":image.source,"revision":image.revision,"member":image.member,"license":format!("{}{}", super::package::NOTICE_MARKER, selection.recipe.license.member)}})
        }).collect::<Vec<_>>();
        let mut notices = Vec::new();
        let mut notice_records = Vec::new();
        for artifact in artifacts.iter().filter(|artifact| {
            self.selections
                .iter()
                .any(|selection| selection.recipe.license == **artifact)
        }) {
            let name = format!("license-{}.txt", notices.len());
            notices.push((name.clone(), bytes_for(artifact).to_vec()));
            notice_records.push(serde_json::json!({"path":name,"source":artifact.source,"revision":artifact.revision,
                "member":artifact.member,"length":artifact.length,"sha256":artifact.sha256}));
        }
        let notice =
            serde_json::to_vec_pretty(&serde_json::json!({"schema":1,"notices":notice_records}))
                .map_err(|e| Error(format!("firmware notices: {e}")))?;
        notices.push(("provenance.json".into(), notice));
        let manifest = serde_json::to_vec_pretty(&serde_json::json!({"schema":1,"images":images}))
            .map_err(|e| Error(format!("firmware manifest: {e}")))?;
        super::Package::assembled(manifest, files, notices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn inventory(name: &str, hardware: &str, revision: &str, board: Option<&str>) -> Inventory {
        Inventory::parse(&serde_json::to_vec(&serde_json::json!({"schema":1,"complete":true,"requirements":[{
            "name":name,"target":{"driver":"realtek","hardware":hardware,"revision":revision,"board":board},"minimum_bytes":4
        }]})).unwrap()).unwrap()
    }
    #[test]
    fn recipes_select_only_observed_exact_bindings_without_xid_expansion() {
        for (name, revision) in [
            ("rtl_nic/rtl8168d-1.fw", "xid-281"),
            ("rtl_nic/rtl8168d-2.fw", "xid-282"),
            ("rtl_nic/rtl8168e-3.fw", "xid-2c9"),
        ] {
            let selected = Plan::select(&inventory(name, "10ec:8168", revision, None)).unwrap();
            assert_eq!(selected.selections.len(), 1);
            assert_eq!(selected.selections[0].request.target.revision, revision);
            assert_eq!(selected.selections[0].recipe.image.member, name);
            assert_eq!(selected.artifacts().len(), 2);
            assert!(
                selected.selections[0]
                    .recipe
                    .image
                    .url()
                    .contains(REALTEK_REVISION)
            );
        }
    }
    #[test]
    fn recipes_refuse_wrong_hardware_board_revision_name_and_no_fallback() {
        for (name, hardware, revision, board) in [
            ("rtl_nic/rtl8168e-3.fw", "10ec:8169", "xid-2c8", None),
            (
                "rtl_nic/rtl8168e-3.fw",
                "10ec:8168",
                "xid-2c8",
                Some("board"),
            ),
            ("rtl_nic/rtl8168e-3.fw", "10ec:8168", "xid-281", None),
            ("rtl_nic/rtl8168d-2.fw", "10ec:8168", "xid-281", None),
            ("rtl_nic/rtl8168e-2.fw", "10ec:8168", "xid-2c8", None),
            ("rtl_nic/rtl8168e-3.fw", "10ec:8168", "xid-2C8", None),
        ] {
            assert!(Plan::select(&inventory(name, hardware, revision, board)).is_err());
        }
        assert!(LICENSE.verify(b"changed license").is_err());
    }

    /// A chip whose file setup has no pin for stays off on every PC that
    /// has it: each request the r8169 driver can make has its pinned file,
    /// and the boot reads the Realtek files for each PCI ID that asks.
    #[test]
    fn every_realtek_firmware_request_has_a_pinned_file() {
        let mut devices = Vec::new();
        for (device, name, revision) in stela_driver_net::realtek::firmware_requests() {
            if !devices.contains(&device) {
                devices.push(device);
            }
            let hardware = format!("10ec:{device:04x}");
            let plan = Plan::select(&inventory(name, &hardware, &revision, None))
                .unwrap_or_else(|_| panic!("{hardware} {revision} {name} has no pinned file"));
            assert_eq!(plan.selections[0].recipe.image.member, name);
        }
        let mut pinned = REALTEK_PCI_DEVICES.to_vec();
        pinned.sort_unstable();
        devices.sort_unstable();
        assert_eq!(pinned, devices);
        for device in stela_driver_net::realtek::PCI_DEVICES {
            assert!(pinned.contains(device) || *device == 0x8169, "{device:04x}");
        }
    }

    /// The pinned member answering an r8152 request, if the request is
    /// well formed and one does.
    fn usb_member(name: &str, hardware: &str, revision: &str) -> Option<&'static str> {
        let inventory = Inventory::parse(&serde_json::to_vec(&serde_json::json!({"schema":1,"complete":true,"requirements":[{
            "name":name,"target":{"driver":"usb-rtl815x","hardware":hardware,"revision":revision,"board":null},"minimum_bytes":4
        }]})).unwrap()).ok()?;
        let plan = Plan::select(&inventory).ok()?;
        assert!(
            plan.selections[0]
                .recipe
                .image
                .url()
                .contains(REALTEK_REVISION)
        );
        Some(plan.selections[0].recipe.image.member)
    }

    /// Each TCR version the r8152 driver names a file for has that file
    /// pinned, under any adapter's USB IDs, and nothing else answers.
    #[test]
    fn every_realtek_usb_firmware_request_has_a_pinned_file() {
        use stela_drivers::usb::ethernet::rtl815x::Revision;
        let mut named = 0;
        for version in 0..=u16::MAX {
            let tcr = format!("tcr-{version:04x}");
            let Some(name) = Revision(version).firmware() else {
                assert!(
                    !REALTEK_USB.iter().any(|recipe| matches!(
                        recipe.consumer,
                        Consumer::RealtekUsb { versions } if versions.contains(&version)
                    )),
                    "{tcr}"
                );
                continue;
            };
            named += 1;
            for hardware in ["usb:0bda:8153:3100", "usb:17ef:a387:3000"] {
                assert_eq!(
                    usb_member(name, hardware, &tcr),
                    Some(name),
                    "{hardware} {tcr}"
                );
            }
            for other in REALTEK_USB.iter().map(|recipe| recipe.image.member) {
                if other != name {
                    assert_eq!(
                        usb_member(other, "usb:0bda:8153:3100", &tcr),
                        None,
                        "{tcr} {other}"
                    );
                }
            }
        }
        assert_eq!(named, 8);
        for (hardware, revision) in [
            ("usb:0bda:8153", "tcr-5c10"),
            ("pci:0bda:8153:3100", "tcr-5c10"),
            ("usb:0BDA:8153:3100", "tcr-5c10"),
            ("usb:0bda:8153:3100", "tcr-5C10"),
            ("usb:0bda:8153:3100", "xid-5c10"),
        ] {
            assert_eq!(
                usb_member("rtl_nic/rtl8153a-2.fw", hardware, revision),
                None
            );
        }
        assert!(REALTEK_USB_LICENSE.verify(b"changed license").is_err());
    }

    /// The `(chip, release)` pairs nouveau's GSP firmware lists name, and
    /// the release strings of its `*_gsps[]` entries, from the patched
    /// checkout when it is there, else from the lines Stela's patch series
    /// adds and removes (which is where a release change is made).
    fn nouveau_gsp_releases() -> (
        std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
        bool,
    ) {
        use std::collections::{BTreeMap, BTreeSet};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party");
        let directory = root.join("linux/drivers/gpu/drm/nouveau/nvkm/subdev/gsp");
        // `NVKM_GSP_FIRMWARE_FMC(gb202, 570.211.01);` names a chip's files.
        let pair = |line: &str| -> Option<(String, String)> {
            let rest = line.split("NVKM_GSP_FIRMWARE_").nth(1)?;
            let (_, args) = rest.split_once('(')?;
            let (chip, release) = args.split_once(')')?.0.split_once(',')?;
            Some((chip.trim().to_owned(), release.trim().to_owned()))
        };
        let mut chips: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let checkout = std::fs::read_dir(&directory)
            .map(|entries| entries.count() > 0)
            .unwrap_or(false);
        if checkout {
            for entry in std::fs::read_dir(&directory).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_none_or(|e| e != "c") {
                    continue;
                }
                for line in std::fs::read_to_string(&path).unwrap().lines() {
                    if let Some((chip, release)) = pair(line) {
                        chips.entry(chip).or_default().insert(release);
                    }
                }
            }
            return (chips, true);
        }
        let mut patches: Vec<_> = std::fs::read_dir(root.join("patches/linux"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        patches.sort();
        for patch in patches {
            let mut gsp_file = false;
            for line in std::fs::read_to_string(&patch).unwrap().lines() {
                if let Some(path) = line.strip_prefix("+++ ") {
                    gsp_file = path.contains("nvkm/subdev/gsp/") && path.ends_with(".c");
                    continue;
                }
                if !gsp_file || line.starts_with("---") {
                    continue;
                }
                let Some((chip, release)) = line.get(1..).and_then(pair) else {
                    continue;
                };
                match line.as_bytes()[0] {
                    b'+' => {
                        chips.entry(chip).or_default().insert(release);
                    }
                    b'-' => {
                        if let Some(set) = chips.get_mut(&chip) {
                            set.remove(&release);
                        }
                    }
                    _ => {}
                }
            }
        }
        chips.retain(|_, set| !set.is_empty());
        (chips, false)
    }

    #[test]
    fn nouveau_the_release_table_and_the_recipes_name_the_same_gsp_releases() {
        let (chips, checkout) = nouveau_gsp_releases();
        // The series moves GeForce Blackwell; a checkout names every family.
        for chip in ["gb202", "gb203", "gb205", "gb206", "gb207"] {
            assert_eq!(
                chips.get(chip).map(|releases| releases.len()),
                Some(1),
                "nouveau names no single release for {chip}"
            );
        }
        if checkout {
            assert!(chips.contains_key("tu102") && chips.contains_key("ad102"));
        }
        for (chip, releases) in &chips {
            let directory = gsp_directory(chip).unwrap_or_else(|| panic!("{chip}"));
            let row = gsp_release(directory).unwrap_or_else(|| panic!("{directory}"));
            // nouveau tries its newest release first; older ones it lists
            // (535.113.01) are only fallbacks Stela provides no files for.
            let version = |release: &str| -> Vec<u32> {
                release
                    .split('.')
                    .map(|part| part.parse().unwrap())
                    .collect()
            };
            let newest = releases.iter().max_by_key(|release| version(release));
            assert_eq!(
                newest.map(String::as_str),
                Some(row.release),
                "nouveau and GSP_RELEASES differ on {chip}"
            );
            // Every file nouveau asks for on the chip has a recipe of that
            // release.
            let mut inventory = Inventory::default();
            require_gsp(&mut inventory, chip).unwrap();
            for request in inventory.requests() {
                if request.name.ends_with(ACR_BOOTLOADER) {
                    continue;
                }
                assert!(
                    request.name.ends_with(&format!("-{}.bin", row.release)),
                    "{}",
                    request.name
                );
                assert!(recipe(request).is_some(), "{}", request.name);
            }
        }
        // Each family is in exactly one row; each NVIDIA release's images
        // are in the catalog, and the catalog's NVIDIA images all belong to
        // a row.
        for (index, row) in GSP_RELEASES.iter().enumerate() {
            for directory in row.directories {
                assert!(
                    GSP_RELEASES[index + 1..]
                        .iter()
                        .all(|other| !other.directories.contains(directory))
                );
            }
            if let GspOrigin::Nvidia(release) = row.origin {
                for (recipe, kind) in release.images.iter().zip(["bootloader", "fmc", "gsp"]) {
                    let member = format!(
                        "nvidia/{}/gsp/{kind}-{}.bin",
                        row.directories[0], row.release
                    );
                    assert_eq!(recipe.image.member, member);
                    assert!(GSP.iter().any(|known| known.image == recipe.image));
                }
            }
        }
        for recipe in GSP {
            let nvidia = matches!(recipe.image.source, NVIDIA_OPEN_GPU | NVIDIA_LINUX_DRIVER);
            assert_eq!(
                nvidia_gsp(&recipe.image).is_some(),
                nvidia,
                "{}",
                recipe.image.member
            );
        }
    }

    fn gsp_member(name: &str) -> Option<&'static str> {
        let request = serde_json::json!({"schema":1,"complete":true,"requirements":[{
            "name":name,"target":{"driver":"nouveau","hardware":"nvidia",
            "revision":"linux-firmware","board":null},"minimum_bytes":1}]});
        let inventory = Inventory::parse(&serde_json::to_vec(&request).unwrap()).unwrap();
        Plan::select(&inventory)
            .ok()
            .map(|plan| plan.selections[0].recipe.image.member)
    }

    #[test]
    fn a_chip_requires_the_gsp_files_of_its_family() {
        let names = |chip| {
            let mut inventory = Inventory::default();
            require_gsp(&mut inventory, chip).unwrap();
            let requests = inventory.requests().iter();
            requests
                .map(|request| request.name.clone())
                .collect::<Vec<_>>()
        };
        for name in names("tu104") {
            assert!(gsp_member(&name).is_some(), "{name}");
            assert!(
                name.starts_with("nvidia/tu104/gsp/") || name == "nvidia/tu104/acr/bl.bin",
                "{name}"
            );
        }
        assert!(names("tu104").iter().any(|name| name.contains("/gsp-")));
        // Turing's FWSEC v2 image boots with the ACR bootloader, and a stick
        // without it stops `fwsec-sb` at `-ENOENT`.
        assert!(
            names("tu104")
                .iter()
                .any(|name| name == "nvidia/tu104/acr/bl.bin")
        );
        assert!(
            names("ga104").iter().all(|name| !name.contains("/acr/")),
            "{:?}",
            names("ga104")
        );
        assert!(
            names("ad104")
                .iter()
                .any(|name| name.contains("/booter_load-"))
        );
        let mut inventory = Inventory::default();
        assert!(require_gsp(&mut inventory, "gp104").is_err());
        assert!(inventory.requests().is_empty());
    }

    #[test]
    fn a_chips_gsp_file_follows_linux_firmwares_links() {
        for (name, member) in [
            (
                "nvidia/ga104/gsp/gsp-570.144.bin",
                "nvidia/ga102/gsp/gsp-570.144.bin",
            ),
            (
                "nvidia/ad103/gsp/gsp-570.144.bin",
                "nvidia/ga102/gsp/gsp-570.144.bin",
            ),
            (
                "nvidia/ad106/gsp/booter_load-570.144.bin",
                "nvidia/ad102/gsp/booter_load-570.144.bin",
            ),
            (
                "nvidia/tu117/gsp/gsp-570.144.bin",
                "nvidia/tu102/gsp/gsp-570.144.bin",
            ),
            (
                "nvidia/tu117/gsp/booter_unload-570.144.bin",
                "nvidia/tu116/gsp/booter_unload-570.144.bin",
            ),
            (
                "nvidia/gb207/gsp/fmc-570.211.01.bin",
                "nvidia/gb202/gsp/fmc-570.211.01.bin",
            ),
            (
                "nvidia/gb206/gsp/gsp-570.211.01.bin",
                "nvidia/gb202/gsp/gsp-570.211.01.bin",
            ),
            // The ACR bootloader follows the same links, unversioned, and
            // every Turing chip shares `tu102`'s copy of it.
            ("nvidia/tu102/acr/bl.bin", "nvidia/tu102/acr/bl.bin"),
            ("nvidia/tu106/acr/bl.bin", "nvidia/tu102/acr/bl.bin"),
            ("nvidia/tu116/acr/bl.bin", "nvidia/tu102/acr/bl.bin"),
            ("nvidia/tu117/acr/bl.bin", "nvidia/tu102/acr/bl.bin"),
        ] {
            assert_eq!(gsp_member(name), Some(member), "{name}");
        }
        for name in [
            "nvidia/ga104/gsp/gsp-535.113.01.bin",
            "nvidia/gk104/gsp/gsp-570.144.bin",
            "nvidia/ga102/gsp/fmc-570.144.bin",
            "nvidia/ga102/acr/bl-570.144.bin",
            // Ampere and later carry a v3 FWSEC image, which boots without a
            // separate bootloader; linux-firmware holds no `acr` file for them.
            "nvidia/ga102/acr/bl.bin",
            "nvidia/ad102/acr/bl.bin",
            "nvidia/gb202/acr/bl.bin",
            "nvidia/gk104/acr/bl.bin",
        ] {
            assert_eq!(gsp_member(name), None, "{name}");
        }
    }

    #[test]
    fn every_chip_finds_each_file_nouveau_boots_it_with() {
        let booters = [
            "tu102", "tu104", "tu106", "tu116", "tu117", "ga100", "ga102",
        ]
        .into_iter()
        .chain(["ga103", "ga104", "ga106", "ga107", "ad102", "ad103"])
        .chain(["ad104", "ad106", "ad107"]);
        for chip in booters {
            for kind in ["booter_load", "booter_unload", "bootloader", "gsp"] {
                let name = format!("nvidia/{chip}/gsp/{kind}-570.144.bin");
                assert!(gsp_member(&name).is_some(), "{name}");
            }
        }
        // Every Turing chip also boots its FWSEC v2 image with the ACR
        // bootloader, which is not a GSP-RM release file.
        for chip in ["tu102", "tu104", "tu106", "tu116", "tu117"] {
            let name = format!("nvidia/{chip}/acr/bl.bin");
            assert!(gsp_member(&name).is_some(), "{name}");
        }
        for chip in ["gh100", "gb100", "gb102"] {
            for kind in ["fmc", "bootloader", "gsp"] {
                let name = format!("nvidia/{chip}/gsp/{kind}-570.144.bin");
                assert!(gsp_member(&name).is_some(), "{name}");
            }
        }
        for chip in ["gb202", "gb203", "gb205", "gb206", "gb207"] {
            for kind in ["fmc", "bootloader", "gsp"] {
                let name = format!("nvidia/{chip}/gsp/{kind}-570.211.01.bin");
                assert!(gsp_member(&name).is_some(), "{name}");
            }
        }
    }

    #[test]
    fn kernel_org_artifacts_use_cgit_plain_urls_and_the_regdb_is_pinned() {
        let artifact = Artifact {
            source: WIRELESS_REGDB,
            revision: "master-2025-01-01",
            member: "regulatory.db",
            length: 1,
            sha256: "00",
        };
        assert_eq!(
            artifact.url(),
            "https://git.kernel.org/pub/scm/linux/kernel/git/wens/wireless-regdb.git/plain/regulatory.db?h=master-2025-01-01"
        );
        assert_eq!(
            LICENSE.url(),
            format!("{LINUX_FIRMWARE}/-/raw/{REALTEK_REVISION}/LICENSES/LICENSE.r8169")
        );
        // linux-firmware members come from git.kernel.org first, GitLab
        // second; every recipe of the catalog but the regulatory database
        // has both.
        assert_eq!(
            LICENSE.urls(),
            [
                format!(
                    "https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/LICENSES/LICENSE.r8169?id={REALTEK_REVISION}"
                ),
                LICENSE.url()
            ]
        );
        assert_eq!(artifact.urls(), [artifact.url()]);
        for recipe in super::super::bundle::recipes() {
            // An image built from NVIDIA's release has its download's sources.
            let image = nvidia_gsp(&recipe.image)
                .map_or(&recipe.image, |(release, part)| release.source(part));
            for artifact in [image, recipe.license] {
                if *artifact == NVIDIA_DRIVER_570_211_01_LICENSE {
                    // The CLI carries it.
                    continue;
                }
                assert_eq!(
                    artifact.urls().len(),
                    if matches!(artifact.source, WIRELESS_REGDB | NVIDIA_OPEN_GPU) {
                        1
                    } else {
                        2
                    },
                    "{}",
                    artifact.member
                );
            }
        }
        // NVIDIA's images come from where NVIDIA publishes them.
        let [bootloader, _, gsp] = &GB20X_570_211_01.images;
        assert_eq!(
            bootloader.image.urls(),
            [
                "https://raw.githubusercontent.com/NVIDIA/open-gpu-kernel-modules/498793d5e2a86c981b83c1bfb31f1f4a082d0f7b/src/nvidia/generated/g_bindata_kgspGetBinArchiveGspRmBoot_GB202.c"
            ]
        );
        assert_eq!(
            gsp.image.urls(),
            [
                "https://download.nvidia.com/XFree86/Linux-x86_64/570.211.01/NVIDIA-Linux-x86_64-570.211.01.run",
                "https://us.download.nvidia.com/XFree86/Linux-x86_64/570.211.01/NVIDIA-Linux-x86_64-570.211.01.run"
            ]
        );
        assert_eq!(bootloader.license.member, "COPYING");
        assert_eq!(*gsp.license, NVIDIA_DRIVER_570_211_01_LICENSE);
        let value = serde_json::json!({"schema":1,"complete":true,"requirements":[{
            "name":"regulatory.db", "target":{"driver":"wifi-regulatory","hardware":"wireless-regdb","revision":"v20","board":null},"minimum_bytes":8
        }]});
        let inventory = Inventory::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let plan = Plan::select(&inventory).unwrap();
        assert_eq!(
            plan.selections[0].recipe.image.url(),
            format!("{WIRELESS_REGDB}/plain/regulatory.db?h={WIRELESS_REGDB_REVISION}")
        );
    }

    fn wifi_inventory(driver: &str, name: &str, hardware: &str) -> Inventory {
        let value = serde_json::json!({"schema":1,"complete":true,"requirements":[{
            "name":name, "target":{"driver":driver,"hardware":hardware,"revision":"observed","board":null},"minimum_bytes":12
        }]});
        Inventory::parse(&serde_json::to_vec(&value).unwrap()).unwrap()
    }

    #[test]
    fn nvidia_device_ids_name_chips_with_pinned_firmware() {
        for (device, chip) in [
            (0x2c05, "gb203"),
            (0x2b85, "gb202"),
            (0x2684, "ad102"),
            (0x2484, "ga104"),
            (0x1e87, "tu104"),
        ] {
            assert_eq!(nvidia_chip(device), Some(chip));
            require_gsp(&mut Inventory::default(), chip).unwrap();
        }
        // Blackwell boots GSP-RM through the FMC, which nouveau requires too.
        let mut inventory = Inventory::default();
        require_gsp(&mut inventory, "gb203").unwrap();
        let names: Vec<_> = inventory
            .requests()
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "nvidia/gb203/gsp/bootloader-570.211.01.bin",
                "nvidia/gb203/gsp/fmc-570.211.01.bin",
                "nvidia/gb203/gsp/gsp-570.211.01.bin",
            ]
        );
        // An NVIDIA GPU's audio function is no GPU.
        assert_eq!(nvidia_chip(0x22e9), None);
    }

    #[test]
    fn wifi_images_are_pinned_by_the_name_each_driver_asks_for() {
        for (driver, name, hardware, member) in [
            (
                "wifi-intel",
                "iwlwifi-ty-a0-gf-a0.pnvm",
                "pci:8086:2725:8086:0084",
                "intel/iwlwifi/iwlwifi-ty-a0-gf-a0.pnvm",
            ),
            (
                "wifi-intel",
                "iwlwifi-Qu-c0-hr-b0-77.ucode",
                "pci:8086:a0f0:8086:0070",
                "intel/iwlwifi/iwlwifi-Qu-c0-hr-b0-77.ucode",
            ),
            (
                "wifi-mt792x",
                "mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
                "pci:14c3:7925:subsys:14c3:7925:rev:00",
                "mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
            ),
        ] {
            let plan = Plan::select(&wifi_inventory(driver, name, hardware)).unwrap();
            assert_eq!(plan.selections[0].recipe.image.member, member);
            assert_eq!(plan.selections[0].request.name, name);
            assert_eq!(plan.artifacts().len(), 2);
        }
    }

    #[test]
    fn wifi_recipes_refuse_another_vendor_or_an_unpinned_image() {
        for (driver, name, hardware) in [
            (
                "wifi-intel",
                "iwlwifi-ty-a0-gf-a0-89.ucode",
                "pci:14c3:7925",
            ),
            (
                "wifi-intel",
                "iwlwifi-ty-a0-gf-a0-88.ucode",
                "pci:8086:2725",
            ),
            (
                "wifi-mt792x",
                "mediatek/WIFI_RAM_CODE_MT7922_1.bin",
                "pci:8086:2725",
            ),
        ] {
            assert!(Plan::select(&wifi_inventory(driver, name, hardware)).is_err());
        }
    }

    fn mediatek_bluetooth(name: &str, hardware: &str, revision: &str) -> Inventory {
        let mut request = wifi_inventory("mediatek-bluetooth-usb-mt79xx-v1", name, hardware)
            .requests()[0]
            .clone();
        request.target.revision = revision.into();
        let mut observed = Inventory::default();
        observed.observe(request.view()).unwrap();
        observed
    }

    #[test]
    fn mediatek_bluetooth_recipe_follows_the_live_registers() {
        let mt7925 = "mediatek/mt7925/BT_RAM_CODE_MT7925_1_1_hdr.bin";
        let live = "mt79xx-v1:legacy-00000000:device-00007925:firmware-00008a00:flavor-00000000";
        let plan = Plan::select(&mediatek_bluetooth(mt7925, "usb:13d3:3602:0100", live)).unwrap();
        assert_eq!(plan.selections[0].recipe.image.member, mt7925);
        assert_eq!(plan.selections[0].request.target.revision, live);
        assert_eq!(plan.artifacts().len(), 2);
        let recipe = plan.selections[0].recipe;
        assert_eq!(
            (recipe.image.revision, recipe.license.revision),
            (MT7925_BLUETOOTH_REVISION, MT7925_BLUETOOTH_REVISION)
        );
        let mt7961 = "mt79xx-v1:legacy-00000000:device-00007961:firmware-00008a01:flavor-00000000";
        for (name, hardware, revision) in [
            (mt7925, "usb:13d3:3602:0100", mt7961),
            (mt7925, "usb:13d3:3602", live),
            (mt7925, "pci:14c3:7925:0000", live),
            (
                mt7925,
                "usb:13d3:3602:0100",
                &live.replace("legacy-00000000", "legacy-00007663"),
            ),
            (
                mt7925,
                "usb:13d3:3602:0100",
                &format!("{live}:extra-00000000"),
            ),
            (
                "mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin",
                "usb:13d3:3602:0100",
                &mt7961.replace("flavor-00000000", "flavor-00000080"),
            ),
        ] {
            assert!(
                Plan::select(&mediatek_bluetooth(name, hardware, revision)).is_err(),
                "{revision}"
            );
        }
    }

    #[test]
    fn rtl8822c_recipe_keeps_observed_consumer_and_redistribution_notice() {
        for device in ["c822", "c82f"] {
            let mut request = wifi_inventory(
                "realtek-wifi",
                "rtw88/rtw8822c_fw.bin",
                &format!("pci:10ec:{device}:subsys:1a3b:3750:rev:01"),
            )
            .requests()[0]
                .clone();
            request.target.revision = "syscfg1-00003000:cut-03".into();
            let mut observed = Inventory::default();
            observed.observe(request.view()).unwrap();
            let plan = Plan::select(&observed).unwrap();
            let selected = &plan.selections()[0];
            assert_eq!(selected.request, observed.requests()[0]);
            assert_eq!(selected.recipe.image.source, LINUX_FIRMWARE);
            assert_eq!(selected.recipe.image.revision, WIFI_FIRMWARE_REVISION);
            assert_eq!(selected.recipe.image.length, 202600);
            assert_eq!(
                selected.recipe.license.member,
                "LICENSES/LICENCE.rtlwifi_firmware.txt"
            );
            assert_eq!(plan.artifacts().len(), 2);
            for (field, value) in [
                ("driver", "wifi-intel"),
                ("hardware", "pci:8086:c822:subsys:1a3b:3750:rev:01"),
                ("hardware", "pci:10ec:b852:subsys:1a3b:3750:rev:01"),
                ("hardware", "pci:10ec:c822:subsys:1a3b:3750:rev:zz"),
                ("revision", "observed"),
                ("revision", "syscfg1-00003000:cut-02"),
                ("revision", "syscfg1-00803000:cut-03"),
                ("revision", "syscfg1-ffffffff:cut-0f"),
                ("name", "rtw89/rtw8852b_fw-2.bin"),
                ("board", "unbound-board"),
            ] {
                let mut request = observed.requests()[0].clone();
                match field {
                    "driver" => request.target.driver = value.into(),
                    "hardware" => request.target.hardware = value.into(),
                    "revision" => request.target.revision = value.into(),
                    "name" => request.name = value.into(),
                    "board" => request.target.board = Some(value.into()),
                    _ => unreachable!(),
                }
                let mut changed = Inventory::default();
                changed.observe(request.view()).unwrap();
                assert!(Plan::select(&changed).is_err(), "{field}: {value}");
            }
        }
    }

    #[test]
    fn intel_uefi_variables_need_no_download() {
        let inventory = wifi_inventory(
            "wifi-intel",
            "uefi/UefiCnvWlanOemSignedPnvm",
            "uefi:92daaf2f-c02b-455b-b2ec-f5a3594f4aea",
        );
        assert!(Plan::select(&inventory).unwrap().selections.is_empty());
    }

    #[test]
    fn intel_rsa_recipes_keep_complete_observed_usb_and_loader_identity() {
        let revision = "37:14:01:03:dev-0005:otp-00-00-00:key-00-00:locks-00-00-00:min-00-00-00:loader-01-1e-1a-00:unlock-00";
        let value = serde_json::json!({"schema":1,"complete":true,"requirements":[{
            "name":"intel/ibt-20-1-3.sfi", "target":{"driver":"intel-bluetooth-usb-rsa","hardware":"usb:8087:0029:0001","revision":revision,"board":null},"minimum_bytes":645
        }]});
        let observed = Inventory::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let plan = Plan::select(&observed).unwrap();
        assert_eq!(plan.selections()[0].request.target.revision, revision);
        assert_eq!(plan.selections()[0].recipe.image.length, 716180);
        assert_eq!(
            plan.selections()[0].recipe.image.revision,
            INTEL_RSA_REVISION
        );
        for (pointer, changed) in [
            ("/requirements/0/name", "intel/ibt-20-1-4.sfi"),
            ("/requirements/0/target/hardware", "usb:8086:0029:0001"),
            ("/requirements/0/target/hardware", "usb:8087:ffff:0001"),
            ("/requirements/0/target/revision", "37:14:01:04"),
            ("/requirements/0/target/board", "some-board"),
        ] {
            let mut changed_value = value.clone();
            *changed_value.pointer_mut(pointer).unwrap() = serde_json::json!(changed);
            let changed = Inventory::parse(&serde_json::to_vec(&changed_value).unwrap()).unwrap();
            assert!(Plan::select(&changed).is_err());
        }
        let mut other_loader = value.clone();
        other_loader["requirements"][0]["target"]["revision"] =
            serde_json::json!(revision.replace("dev-0005", "dev-0006"));
        let other = Inventory::parse(&serde_json::to_vec(&other_loader).unwrap()).unwrap();
        let other = Plan::select(&other).unwrap();
        assert_ne!(
            plan.selections()[0].request.target,
            other.selections()[0].request.target
        );
        assert_eq!(
            other.selections()[0].request.target.revision,
            revision.replace("dev-0005", "dev-0006")
        );
    }

    #[test]
    fn intel_tlv_recipes_select_ibt_0040_0041_for_listed_usb_pid_and_tlv_digest() {
        let revision =
            "tlv-v1:sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let value = serde_json::json!({"schema":1,"complete":true,"requirements":[
            {"name":"intel/ibt-0040-0041.sfi","target":{"driver":"intel-bluetooth-usb-tlv","hardware":"usb:8087:0033:0000","revision":revision,"board":null},"minimum_bytes":965},
            {"name":"intel/ibt-0040-0041.ddc","target":{"driver":"intel-bluetooth-usb-tlv","hardware":"usb:8087:0033:0000","revision":revision,"board":null},"minimum_bytes":3}
        ]});
        let observed = Inventory::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let plan = Plan::select(&observed).unwrap();
        assert_eq!(plan.selections().len(), 2);
        assert_eq!(plan.selections()[0].recipe.image.length, 721052);
        assert_eq!(plan.selections()[1].recipe.image.length, 9);
        assert_eq!(
            plan.selections()[0].recipe.image.revision,
            WIFI_FIRMWARE_REVISION
        );
        for (pointer, changed) in [
            ("/requirements/0/name", "intel/ibt-0040-0042.sfi"),
            ("/requirements/0/target/hardware", "usb:8086:0033:0000"),
            ("/requirements/0/target/hardware", "usb:8087:0029:0000"),
            ("/requirements/0/target/revision", "tlv-v1:sha256:deadbeef"),
            ("/requirements/0/target/board", "some-board"),
        ] {
            let mut changed_value = value.clone();
            *changed_value.pointer_mut(pointer).unwrap() = serde_json::json!(changed);
            let changed = Inventory::parse(&serde_json::to_vec(&changed_value).unwrap()).unwrap();
            assert!(Plan::select(&changed).is_err());
        }
    }

    /// A legacy ROM is answered by the file its own version names, or by the
    /// default; never by another version's, and only for Stone Peak's ID.
    #[test]
    fn intel_rom_requests_get_their_versions_patch_or_the_default() {
        let member = |name: &str, hardware: &str, revision: &str| {
            let value = serde_json::json!({"schema":1,"complete":true,"requirements":[{
                "name":name,"target":{"driver":"intel-bluetooth-usb-rom","hardware":hardware,
                "revision":revision,"board":null},"minimum_bytes":7}]});
            let observed = Inventory::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
            recipe(&observed.requests()[0]).map(|recipe| recipe.image.member)
        };
        let usb = "usb:8087:0a2a:0001";
        for (revision, name) in [
            (
                "37:08:10:fw-01-10-02-27-0d",
                "intel/ibt-hw-37.8.10-fw-1.10.2.27.d.bseq",
            ),
            (
                "37:08:10:fw-01-10-03-11-0e",
                "intel/ibt-hw-37.8.10-fw-1.10.3.11.e.bseq",
            ),
            (
                "37:08:10:fw-22-50-19-14-0f",
                "intel/ibt-hw-37.8.10-fw-22.50.19.14.f.bseq",
            ),
        ] {
            assert_eq!(member(name, usb, revision), Some(name));
            let default = "intel/ibt-hw-37.8.bseq";
            assert_eq!(member(default, usb, revision), Some(default));
            for other in INTEL_ROM.iter().map(|recipe| recipe.image.member) {
                if other != name && other != default {
                    assert_eq!(member(other, usb, revision), None, "{other}");
                }
            }
            for hardware in [
                "usb:8087:0a2b:0001",
                "usb:8087:07dc:0001",
                "usb:8087:0a2a:1",
            ] {
                assert_eq!(member(name, hardware, revision), None, "{hardware}");
            }
        }
        for revision in [
            "37:07:10:fw-01-10-02-27-0d",
            "37:08:10:fw-01-10-02-27",
            "37:08:10:fw-01-10-02-27-0d-00",
            "37:08:10:fw-01-10-02-27-xd",
            "37:08:10",
        ] {
            assert_eq!(member("intel/ibt-hw-37.8.bseq", usb, revision), None);
        }
    }

    /// The Intel Bluetooth requests testers' boots logged with no pinned
    /// source, word for word: italiano's Wireless-AC 9560 (0.6.5 test 4,
    /// 2026-12-06), cranberry314's Meteor Lake AX211 and a Core Ultra 9
    /// 285H's Arrow Lake radio (2026-12-05), lecionder's AX201 (2026-11-30)
    /// and someone12345656657's AX201-class TLV controller, which asked for
    /// a name WHENCE links (2026-12-02). Each is answered, at its file's
    /// pinned revision, a linked name by its file. The boot loader's fields
    /// name the legacy file: a revision of the loader naming another, a
    /// variant btintel names otherwise, or a field that is no hex byte is
    /// answered by none.
    #[test]
    fn intel_bluetooth_requests_testers_logged_are_answered() {
        let rsa = "37:11:10:01:dev-0002:otp-10-13-00:key-00-01:locks-01-01-00:min-01-0a-0e:loader-2a-34-0f-00:unlock-00";
        let ax201 = "37:13:00:04:dev-0002:otp-11-11-00:key-00-01:locks-01-01-00:min-01-0a-0e:loader-00-1e-12-00:unlock-00";
        let meteor =
            "tlv-v1:sha256:225d3fc768595367dc55ac5ed88fb66c87eaf71845f7952ad7f6aefae1ff5709";
        let arrow =
            "tlv-v1:sha256:fe9a0f686bf660164d25edaef41ee47a746a38190f3415ef58e01b5b51687b99";
        let linked =
            "tlv-v1:sha256:4cb24209ab1847ed8274cb04f228415479a2701183bd4889e85bb0ed1cf4425a";
        let request = |name: &str, driver: &str, hardware: &str, revision: &str, minimum: usize| {
            serde_json::json!({"name":name,"target":{"driver":driver,"hardware":hardware,
                "revision":revision,"board":null},"minimum_bytes":minimum})
        };
        let rsa_driver = "intel-bluetooth-usb-rsa";
        let tlv_driver = "intel-bluetooth-usb-tlv";
        let value = serde_json::json!({"schema":1,"complete":true,"requirements":[
            request("intel/ibt-17-16-1.sfi", rsa_driver, "usb:8087:0aaa:0002", rsa, 645),
            request("intel/ibt-17-16-1.ddc", rsa_driver, "usb:8087:0aaa:0002", rsa, 3),
            request("intel/ibt-0180-0041.sfi", tlv_driver, "usb:8087:0033:0000", meteor, 965),
            request("intel/ibt-0180-0041.ddc", tlv_driver, "usb:8087:0033:0000", meteor, 3),
            request("intel/ibt-0093-0291.sfi", tlv_driver, "usb:8087:0037:0000", arrow, 965),
            request("intel/ibt-0093-0291.ddc", tlv_driver, "usb:8087:0037:0000", arrow, 3),
            request("intel/ibt-19-0-4.sfi", rsa_driver, "usb:8087:0026:0002", ax201, 645),
            request("intel/ibt-19-0-4.ddc", rsa_driver, "usb:8087:0026:0002", ax201, 3),
            request("intel/ibt-1040-4150.sfi", tlv_driver, "usb:8087:0026:0002", linked, 965),
            request("intel/ibt-1040-4150.ddc", tlv_driver, "usb:8087:0026:0002", linked, 3),
        ]});
        let observed = Inventory::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let plan = Plan::select(&observed).unwrap();
        let chosen: Vec<_> = plan
            .selections()
            .iter()
            .map(|s| {
                (
                    s.recipe.image.member,
                    s.recipe.image.length,
                    s.recipe.image.revision,
                )
            })
            .collect();
        assert_eq!(
            chosen,
            [
                ("intel/ibt-17-16-1.sfi", 653852, INTEL_RSA_REVISION),
                ("intel/ibt-17-16-1.ddc", 14, INTEL_RSA_REVISION),
                ("intel/ibt-0180-0041.sfi", 826428, WIFI_FIRMWARE_REVISION),
                ("intel/ibt-0180-0041.ddc", 9, WIFI_FIRMWARE_REVISION),
                ("intel/ibt-0093-0291.sfi", 985652, WIFI_FIRMWARE_REVISION),
                ("intel/ibt-0093-0291.ddc", 4, WIFI_FIRMWARE_REVISION),
                ("intel/ibt-19-0-4.sfi", 801412, WIFI_FIRMWARE_REVISION),
                ("intel/ibt-19-0-4.ddc", 9, WIFI_FIRMWARE_REVISION),
                ("intel/ibt-1040-0041.sfi", 721052, WIFI_FIRMWARE_REVISION),
                ("intel/ibt-1040-0041.ddc", 9, WIFI_FIRMWARE_REVISION),
            ]
        );
        // Another AX201 loader name WHENCE links: the same file.
        let mut other = value.clone();
        other["requirements"][6]["name"] = serde_json::json!("intel/ibt-19-32-4.sfi");
        other["requirements"][6]["target"]["revision"] =
            serde_json::json!(ax201.replacen("37:13:00:04", "37:13:20:04", 1));
        let other = Inventory::parse(&serde_json::to_vec(&other).unwrap()).unwrap();
        let plan = Plan::select(&other).unwrap();
        assert_eq!(
            plan.selections()[6].recipe.image.member,
            "intel/ibt-19-0-4.sfi"
        );
        for revision in [
            rsa.replacen("37:11:10:01", "37:11:10:02", 1),
            rsa.replacen("37:11:10:01", "37:11:00:01", 1),
            rsa.replacen("37:11:10:01", "37:0b:10:01", 1),
            rsa.replacen("37:11:10:01", "37:11:1g:01", 1),
            rsa.replacen("37:11:10:01", "38:11:10:01", 1),
        ] {
            let mut changed = value.clone();
            changed["requirements"][0]["target"]["revision"] = serde_json::json!(revision);
            let changed = Inventory::parse(&serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(Plan::select(&changed).is_err(), "{revision}");
        }
    }

    /// The Intel Bluetooth names 0.6.6 and 0.6.7 boots logged as missing
    /// (2026-12-17), word for word with their targets: tyas0677's i5-12500
    /// desktop (ibt-1040-1050), twelar's MSI GF63 12VE and florentinity_'s
    /// Lenovo V15 G5 (ibt-0040-4150), all TLV controllers at 8087:0026.
    /// Each is a name WHENCE links, answered by the file it links to; the
    /// 1050 sibling of 0040 is too.
    #[test]
    fn intel_bluetooth_linked_cnvr_names_are_answered_by_their_files() {
        let request = |name: &str, digest: &str| {
            serde_json::json!({"name":name,"target":{"driver":"intel-bluetooth-usb-tlv",
                "hardware":"usb:8087:0026:0002","revision":format!("tlv-v1:sha256:{digest}"),
                "board":null},"minimum_bytes":if name.ends_with(".ddc") { 3 } else { 965 }})
        };
        let tyas = "054f237ba093f18490c07fb51e1e5d831ef8f5ba9d4f2a52bf4e7201bd7efac0";
        let twelar = "1ea7b9c6c073375a25e57da09b919e0e1a4371bb9b234869fdd72e99dc3564b0";
        let florentinity = "40d3f4985b497091bb1f730a84becd0e9bbe4ed779964fef3add6ee468542baa";
        let value = serde_json::json!({"schema":1,"complete":true,"requirements":[
            request("intel/ibt-1040-1050.sfi", tyas),
            request("intel/ibt-1040-1050.ddc", tyas),
            request("intel/ibt-0040-4150.sfi", twelar),
            request("intel/ibt-0040-4150.ddc", twelar),
            request("intel/ibt-0040-4150.sfi", florentinity),
            request("intel/ibt-0040-1050.ddc", florentinity),
        ]});
        let observed = Inventory::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let plan = Plan::select(&observed).unwrap();
        let chosen: Vec<_> = plan
            .selections()
            .iter()
            .map(|s| (s.recipe.image.member, s.recipe.image.length))
            .collect();
        assert_eq!(
            chosen,
            [
                ("intel/ibt-1040-0041.sfi", 721052),
                ("intel/ibt-1040-0041.ddc", 9),
                ("intel/ibt-0040-0041.sfi", 721052),
                ("intel/ibt-0040-0041.ddc", 9),
                ("intel/ibt-0040-0041.sfi", 721052),
                ("intel/ibt-0040-0041.ddc", 9),
            ]
        );
        // A CNVr stepping WHENCE has no link for stays unanswered.
        let mut other = value.clone();
        other["requirements"][0]["name"] = serde_json::json!("intel/ibt-1040-9999.sfi");
        let other = Inventory::parse(&serde_json::to_vec(&other).unwrap()).unwrap();
        assert!(Plan::select(&other).is_err());
    }

    #[cfg(feature = "std")]
    #[test]
    fn generated_package_validates_notices_and_publishes_them_before_manifest() {
        const SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        static NOTICE: Artifact = Artifact {
            source: "https://vendor.invalid",
            revision: "synthetic-v1",
            member: "NOTICE",
            length: 3,
            sha256: SHA,
        };
        static SYNTHETIC: Recipe = Recipe {
            image: Artifact {
                source: "https://vendor.invalid",
                revision: "synthetic-v1",
                member: "fixture.bin",
                length: 3,
                sha256: SHA,
            },
            license: &NOTICE,
            consumer: Consumer::Realtek { mask: 0, value: 0 },
        };
        let request = inventory("fixture.bin", "10ec:8168", "xid-2c8", None).requests()[0].clone();
        let plan = Plan {
            selections: alloc::vec![Selection {
                request,
                recipe: &SYNTHETIC
            }],
        };
        assert!(
            plan.package(|artifact| Ok(if artifact.member == "NOTICE" {
                b"bad".to_vec()
            } else {
                b"abc".to_vec()
            }))
            .is_err()
        );
        let package = plan.package(|_| Ok(b"abc".to_vec())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("firmware");
        let mut before_manifest = false;
        package
            .publish_checkpointed(&target, |path| {
                if path.file_name().is_some_and(|name| name == "manifest.json") {
                    let objects = std::fs::read_dir(target.join("objects"))
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    assert_eq!(
                        std::fs::read(objects.join("license-0.txt")).unwrap(),
                        b"abc"
                    );
                    assert!(objects.join("provenance.json").is_file());
                    assert!(!target.join("manifest.json").exists());
                    before_manifest = true;
                }
                Ok(())
            })
            .unwrap();
        assert!(before_manifest);
        assert_eq!(
            super::super::Package::read(&target).unwrap().inventory(),
            (1, 3)
        );
        let original_manifest = std::fs::read(target.join("manifest.json")).unwrap();
        let parsed = super::super::Manifest::parse(&original_manifest).unwrap();
        let objects = target
            .join(parsed.images[0].path)
            .parent()
            .unwrap()
            .to_path_buf();
        let original_notice = std::fs::read(objects.join("license-0.txt")).unwrap();
        let original_index = std::fs::read(objects.join("provenance.json")).unwrap();
        let imported = super::super::Package::read(&target).unwrap();
        let destination = dir.path().join("imported");
        imported.publish(&destination).unwrap();
        let imported_manifest = std::fs::read(destination.join("manifest.json")).unwrap();
        let imported = super::super::Manifest::parse(&imported_manifest).unwrap();
        let imported_objects = destination
            .join(imported.images[0].path)
            .parent()
            .unwrap()
            .to_path_buf();
        assert_eq!(
            std::fs::read(imported_objects.join("license-0.txt")).unwrap(),
            original_notice
        );
        assert_eq!(
            std::fs::read(imported_objects.join("provenance.json")).unwrap(),
            original_index
        );
        assert_eq!(
            parsed.images[0].provenance.license,
            imported.images[0].provenance.license
        );
        assert_eq!(parsed.images[0].sha256, imported.images[0].sha256);
        assert_eq!(
            super::super::Package::read(&destination)
                .unwrap()
                .inventory(),
            (1, 3)
        );
        std::fs::remove_file(objects.join("provenance.json")).unwrap();
        assert!(super::super::Package::read(&target).is_err());
        std::fs::write(objects.join("provenance.json"), &original_index).unwrap();
        std::fs::write(objects.join("license-0.txt"), b"bad").unwrap();
        assert!(super::super::Package::read(&target).is_err());
        std::fs::write(objects.join("license-0.txt"), &original_notice).unwrap();
        for (key, value) in [
            ("path", "../escape.txt"),
            ("member", "another-license"),
            (
                "sha256",
                "0000000000000000000000000000000000000000000000000000000000000000",
            ),
        ] {
            let mut changed: serde_json::Value = serde_json::from_slice(&original_index).unwrap();
            changed["notices"][0][key] = serde_json::json!(value);
            std::fs::write(
                objects.join("provenance.json"),
                serde_json::to_vec(&changed).unwrap(),
            )
            .unwrap();
            assert!(super::super::Package::read(&target).is_err(), "{key}");
        }
        std::fs::write(objects.join("provenance.json"), &original_index).unwrap();
        #[cfg(unix)]
        {
            std::fs::remove_file(objects.join("license-0.txt")).unwrap();
            std::os::unix::fs::symlink(objects.join("0.bin"), objects.join("license-0.txt"))
                .unwrap();
            assert!(super::super::Package::read(&target).is_err());
        }
    }
}

#[cfg(test)]
mod wireless_resource_tests;
