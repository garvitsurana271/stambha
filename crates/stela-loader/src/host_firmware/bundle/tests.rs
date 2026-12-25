use super::*;

/// The bundle without the ports: 132 files, 200.3 MiB (upstream's 88 files
/// and 177.0 MiB, the fork's Realtek Bluetooth files, rtw88's RTL8821C
/// firmware, Intel TLV AX211 ibt-0040-0041 firmware/DDC, and the Intel
/// Bluetooth firmware of the Wireless-AC 9560 and the AX201, of Meteor
/// Lake's AX211 and of Arrow Lake's Wi-Fi 7 radio, whose DDCs are the
/// AX211's but the 9560's and Arrow Lake's, MT7902's two images and
/// MT7920's two, the BCM4350's two, and the Bluetooth files of the AX210,
/// the BE200, the 9260, the 8265 and the 8260 and of the RTL8761BU,
/// RTL8822B and RTL8852BU, and the Intel Wi-Fi driver's four of Jefferson
/// Peak, and the Wireless-AC 3165's one and its four Bluetooth files).
const BASE: (usize, usize) = (132, 210_010_955);
/// What each port adds to the bundle, as files and bytes, and how many of
/// its recipes hold another's bytes. amdgpu: 349 files, 60.6 MiB; `mec2`
/// and `mec` of most families and a revision's files that did not change
/// are one file. xe: 22 files, 5.4 MiB (GuC and display programs, and the
/// GSC images Meteor Lake's and Lunar Lake's media C6 needs; no HuC). i915:
/// 5 files, 59.5 KiB.
const AMD: (usize, usize, usize) = (349, 63_515_756, 62);
const INTEL: (usize, usize, usize) = (22, 5_687_884, 0);
const I915: (usize, usize, usize) = (5, 60_900, 0);
use stela_driver_core::firmware::{Provenance, Resource, Target};

#[test]
fn the_complete_bundle_holds_every_recipe_once_by_content() {
    let objects = objects();
    for recipe in recipes() {
        assert!(
            objects
                .iter()
                .any(|object| object.sha256 == recipe.image.sha256),
            "{}",
            recipe.image.member
        );
    }
    let mut digests: Vec<_> = objects.iter().map(|object| object.sha256).collect();
    digests.sort_unstable();
    digests.dedup();
    assert_eq!(digests.len(), objects.len());
    let (count, bytes) = size();
    assert_eq!(count, objects.len());
    // The RTL8168H and RTL8168M share a file, as the RTL9151A and RTL9151AS
    // do; the AX201's, the AX211's and Meteor Lake's Intel Bluetooth DDCs
    // are one file, the AX210's and the 9260's among them, the 9260's older
    // revision's is the 9560's and the BE200's is Arrow Lake's, and
    // ibt-1040-0041 is ibt-0040-0041 (both files); each port adds its own
    // files.
    let mut expected = (BASE.0, BASE.1, 10);
    for (built, port) in [
        (Ports::BUILT.amd, AMD),
        (Ports::BUILT.intel, INTEL),
        (Ports::BUILT.i915, I915),
    ] {
        if built {
            expected = (
                expected.0 + port.0,
                expected.1 + port.1,
                expected.2 + port.2,
            );
        }
    }
    assert_eq!((count, bytes), (expected.0, expected.1), "{count} {bytes}");
    assert_eq!(count + expected.2, recipes().count());
    // The GPU's large images come last, for a volume short of room.
    assert_eq!(objects.last().unwrap().length, 64_116_464);
    let manifest = manifest(&complete()).unwrap();
    let bundle = Bundle::parse(&manifest).unwrap();
    assert_eq!(bundle.objects.len(), count);
    assert!(bundle.missing().is_empty());
    assert_eq!(bundle.notices.len(), notices().len());
    for notice in &bundle.notices {
        assert!(
            notice.member.contains("LICEN") || notice.member == "COPYING",
            "{}",
            notice.member
        );
    }
}

#[test]
fn a_shared_file_is_stored_once_and_a_partial_bundle_names_what_it_lacks() {
    let first = recipes::GSP[0].image;
    let notice = *recipes::GSP[0].license;
    let alias = Artifact {
        member: "nvidia/other/gsp/alias.bin",
        ..first
    };
    // Two names for the same content: one file.
    let mut files: Vec<(&Artifact, &Artifact)> = Vec::new();
    for artifact in [&first, &alias] {
        if !files.iter().any(|(seen, _)| seen.sha256 == artifact.sha256) {
            files.push((artifact, &notice));
        }
    }
    let bytes = manifest(&files).unwrap();
    let bundle = Bundle::parse(&bytes).unwrap();
    assert_eq!(bundle.objects.len(), 1);
    assert_eq!(bundle.missing().len(), size().0 - 1);
    // A duplicate digest, a path off its digest, or a dangling notice is
    // refused.
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let object = value["objects"][0].clone();
    value["objects"].as_array_mut().unwrap().push(object);
    assert!(Bundle::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["objects"][0]["path"] = "other.bin".into();
    assert!(Bundle::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["objects"][0]["license"] = "licenses/none.txt".into();
    assert!(Bundle::parse(&serde_json::to_vec(&value).unwrap()).is_err());
}

fn members(selection: &Selection) -> Vec<&'static str> {
    let mut members: Vec<_> = selection
        .wanted
        .iter()
        .map(|(artifact, _)| artifact.member)
        .collect();
    members.sort_unstable();
    members
}

/// The USB Bluetooth and Ethernet files every boot reads, sorted; a file of
/// the same bytes as another's is read once, under its first name (the
/// AX211's and Meteor Lake's Intel DDC under the AX201's).
const USB: [&str; 39] = [
    "intel/ibt-0040-0041.sfi",
    "intel/ibt-0041-0041.sfi",
    "intel/ibt-0093-0291.ddc",
    "intel/ibt-0093-0291.sfi",
    "intel/ibt-0180-0041.sfi",
    "intel/ibt-0291-0291.sfi",
    "intel/ibt-11-5.ddc",
    "intel/ibt-11-5.sfi",
    "intel/ibt-12-16.ddc",
    "intel/ibt-12-16.sfi",
    "intel/ibt-17-16-1.ddc",
    "intel/ibt-17-16-1.sfi",
    "intel/ibt-18-0-1.sfi",
    "intel/ibt-18-16-1.sfi",
    "intel/ibt-19-0-4.ddc",
    "intel/ibt-19-0-4.sfi",
    "intel/ibt-20-1-3.ddc",
    "intel/ibt-20-1-3.sfi",
    "intel/ibt-hw-37.8.10-fw-1.10.2.27.d.bseq",
    "intel/ibt-hw-37.8.10-fw-1.10.3.11.e.bseq",
    "intel/ibt-hw-37.8.10-fw-22.50.19.14.f.bseq",
    "intel/ibt-hw-37.8.bseq",
    "mediatek/BT_RAM_CODE_MT7922_1_1_hdr.bin",
    "mediatek/BT_RAM_CODE_MT7961_1_2_hdr.bin",
    "mediatek/mt7925/BT_RAM_CODE_MT7925_1_1_hdr.bin",
    "rtl_bt/rtl8761bu_config.bin",
    "rtl_bt/rtl8761bu_fw.bin",
    "rtl_bt/rtl8822b_config.bin",
    "rtl_bt/rtl8822b_fw.bin",
    "rtl_bt/rtl8852bu_fw.bin",
    "rtl_bt/rtl8852cu_fw.bin",
    "rtl_bt/rtl8852cu_fw_v2.bin",
    "rtl_nic/rtl8153a-2.fw",
    "rtl_nic/rtl8153a-3.fw",
    "rtl_nic/rtl8153a-4.fw",
    "rtl_nic/rtl8153b-2.fw",
    "rtl_nic/rtl8153c-1.fw",
    "rtl_nic/rtl8156a-2.fw",
    "rtl_nic/rtl8156b-2.fw",
];

fn pci(vendor: u16, device: u16, class: u8) -> Pci {
    Pci {
        segment: 0,
        bus: 0,
        vendor,
        device,
        class,
        bridge: None,
    }
}

/// A PCI port on bus 0 whose secondary bus is `secondary`.
fn port(secondary: u8) -> Pci {
    Pci {
        bridge: Some((secondary, secondary)),
        ..pci(0x8086, 0x7ab8, 0x06)
    }
}

#[test]
fn a_boot_selects_exactly_the_files_its_pci_functions_need() {
    // No device of a supported family: the USB Bluetooth and Ethernet files alone.
    let none = select(&[pci(0x8086, 0x125c, 0x02), pci(0x1b36, 0x000d, 0x0c)]);
    assert_eq!(members(&none), USB);
    assert!(none.unknown.is_empty());
    // An RTX 5080 (GB203) and its audio function, an MT7925 and an RTL8168.
    let pc = select(&[
        pci(0x10de, 0x2c02, 0x03),
        pci(0x10de, 0x22e9, 0x04),
        pci(0x14c3, 0x7925, 0x02),
        pci(0x10ec, 0x8168, 0x02),
    ]);
    let mut expected: Vec<&str> = USB.to_vec();
    expected.extend([
        "mediatek/mt7925/WIFI_MT7925_PATCH_MCU_1_1_hdr.bin",
        "mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
        "nvidia/gb202/gsp/bootloader-570.211.01.bin",
        "nvidia/gb202/gsp/fmc-570.211.01.bin",
        "nvidia/gb202/gsp/gsp-570.211.01.bin",
        "regulatory.db",
        "regulatory.db.p7s",
    ]);
    expected.extend(recipes::REALTEK.iter().map(|recipe| recipe.image.member));
    expected.sort_unstable();
    expected.dedup();
    assert_eq!(members(&pc), expected);
    // A Realtek chip under an alias ID, such as a Killer E2600, reads them too.
    let killer = select(&[pci(0x10ec, 0x2600, 0x02)]);
    assert!(members(&killer).contains(&"rtl_nic/rtl8168h-2.fw"));
    assert_eq!(
        pc.wanted
            .iter()
            .find(|(artifact, _)| artifact.length == 64_116_464)
            .unwrap()
            .1,
        "pci 10de:2c02"
    );
    // About the GSP image and the small files, the USB files' 12.5 MB among
    // them, not the whole bundle.
    assert!(pc.bytes() < 80_000_000, "{}", pc.bytes());
    // An AX210: its image and PNVM and the database.
    let ax210 = select(&[pci(0x8086, 0x2725, 0x02)]);
    let mut expected: Vec<&str> = USB.to_vec();
    expected.extend([
        "intel/iwlwifi/iwlwifi-ty-a0-gf-a0-89.ucode",
        "intel/iwlwifi/iwlwifi-ty-a0-gf-a0.pnvm",
        "regulatory.db",
        "regulatory.db.p7s",
    ]);
    expected.sort_unstable();
    assert_eq!(members(&ax210), expected);
    #[cfg(feature = "amdgpu-port")]
    {
        // With the AMD port. Ryzen 9000 graphics, which amdgpu identifies by IP
        // discovery: every file named after an IP version; its HDMI audio
        // function needs none; a Navi 10 card, which amdgpu's table names: its
        // family's files; and a Radeon HD 5000 card, which amdgpu leaves to
        // radeon: none.
        let ryzen = select_for(
            &[
                pci(0x1002, 0x13c0, 0x03),
                pci(0x1002, 0x1640, 0x04),
                pci(0x1002, 0x731f, 0x03),
                pci(0x1002, 0x6898, 0x03),
            ],
            Ports::ALL,
        );
        let amd: Vec<&Artifact> = recipes::AmdGpu::Discovered
            .files()
            .chain(recipes::AmdGpu::of(0x731f).files())
            .map(|recipe| &recipe.image)
            .collect();
        let found = members(&ryzen);
        for member in ["amdgpu/gc_10_3_6_pfp.bin", "amdgpu/navi10_pfp.bin"] {
            assert!(found.contains(&member), "{member}");
        }
        assert!(
            found.iter().all(|member| USB.contains(member)
                || amd.iter().any(|artifact| artifact.member == *member))
        );
        // Files of the same bytes are read once.
        let mut digests: Vec<&str> = amd.iter().map(|artifact| artifact.sha256).collect();
        digests.sort_unstable();
        digests.dedup();
        assert_eq!(found.len(), USB.len() + digests.len());
        assert!(ryzen.unknown.is_empty());
        // The files amdgpu loaded on an RX 9070 XT (Navi 48) and an RX 6800 XT
        // (Navi 21) under Stela, display core included, are among theirs, but
        // the video engine's, which Stela now leaves out.
        for (device, loaded) in [
            (
                0x7550,
                &[
                    "gc_12_0_1_imu",
                    "gc_12_0_1_me",
                    "gc_12_0_1_mec",
                    "gc_12_0_1_pfp",
                    "gc_12_0_1_rlc",
                    "gc_12_0_1_uni_mes",
                    "psp_14_0_3_sos",
                    "psp_14_0_3_ta",
                    "sdma_7_0_1",
                    "smu_14_0_3",
                    "dcn_4_0_1_dmcub",
                ],
            ),
            (
                0x73bf,
                &[
                    "sienna_cichlid_ce",
                    "sienna_cichlid_me",
                    "sienna_cichlid_mec",
                    "sienna_cichlid_mec2",
                    "sienna_cichlid_pfp",
                    "sienna_cichlid_rlc",
                    "sienna_cichlid_sdma",
                    "sienna_cichlid_smc",
                    "sienna_cichlid_sos",
                    "sienna_cichlid_ta",
                    "sienna_cichlid_dmcub",
                ],
            ),
        ] {
            let card = select_for(&[pci(0x1002, device, 0x03)], Ports::ALL);
            let found = members(&card);
            for file in loaded {
                let member = format!("amdgpu/{file}.bin");
                let held = recipes::AMDGPU
                    .iter()
                    .find(|recipe| recipe.image.member == member)
                    .unwrap_or_else(|| panic!("{member}"));
                // `mec2` may be read as `mec`'s bytes.
                assert!(
                    found
                        .iter()
                        .any(|name| recipes::AMDGPU.iter().any(|recipe| {
                            recipe.image.member == *name && recipe.image.sha256 == held.image.sha256
                        })),
                    "{device:04x} {member}"
                );
            }
            assert!(card.unknown.is_empty());
        }
    }
    #[cfg(any(feature = "xe-port", feature = "i915-port"))]
    {
        // With the Intel ports. A Tiger Lake GPU (xe's table): its GuC and DMC,
        // and no HuC. An Ice Lake GPU, which i915 drives: its display program. A
        // Broadwell GPU, which no driver here drives, selects nothing and is not
        // named as lacking files: no driver here would read them.
        let intel = [
            pci(0x8086, 0x9a49, 0x03),
            pci(0x8086, 0x8a56, 0x03),
            pci(0x8086, 0x1616, 0x03),
        ];
        let both = select_for(&intel, Ports::ALL);
        let mut expected: Vec<&str> = USB.to_vec();
        expected.extend([
            "i915/icl_dmc_ver1_09.bin",
            "i915/tgl_dmc_ver2_12.bin",
            "i915/tgl_guc_70.bin",
        ]);
        expected.sort_unstable();
        assert_eq!(members(&both), expected);
        assert!(both.unknown.is_empty());
        // Each driver's files only with its port.
        let xe_only = select_for(
            &intel,
            Ports {
                i915: false,
                ..Ports::ALL
            },
        );
        assert!(!members(&xe_only).contains(&"i915/icl_dmc_ver1_09.bin"));
        assert!(members(&xe_only).contains(&"i915/tgl_guc_70.bin"));
        let i915_only = select_for(
            &intel,
            Ports {
                intel: false,
                ..Ports::ALL
            },
        );
        assert!(members(&i915_only).contains(&"i915/icl_dmc_ver1_09.bin"));
        assert!(!members(&i915_only).contains(&"i915/tgl_guc_70.bin"));
    }
    // An NVIDIA display chip no recipe covers is named once.
    let old = select(&[pci(0x10de, 0x1b80, 0x03), pci(0x10de, 0x1b80, 0x03)]);
    assert_eq!(old.unknown, ["pci 10de:1b80"]);
    assert_eq!(old.unknown_lines().count(), 1);
    assert_eq!(members(&old), USB);
}

#[test]
fn the_handoff_manifest_keeps_an_older_per_pc_manifest_beside_bundle_files() {
    let older = serde_json::to_vec(&serde_json::json!({"schema":1,"images":[{
        "name":"rtl_nic/rtl8168e-3.fw", "path":"0.bin",
        "target":{"driver":"realtek","hardware":"10ec:8168","revision":"xid-2c8","board":null},
        "provenance":{"source":"synthetic-fixture","revision":"v1","member":"one.bin","license":"CC0-1.0"},
        "length":3,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}]}))
    .unwrap();
    let older = super::super::Manifest::parse(&older).unwrap();
    let bytes = manifest(&complete()).unwrap();
    let bundle = Bundle::parse(&bytes).unwrap();
    let selected: Vec<_> = bundle.objects.iter().take(2).collect();
    let handoff = handoff_manifest(Some(&older), &selected).unwrap();
    let parsed = super::super::Manifest::parse(&handoff).unwrap();
    assert_eq!(parsed.images.len(), 3);
    assert_eq!(parsed.images[0].name, "rtl_nic/rtl8168e-3.fw");
    assert_eq!(parsed.images[0].target.revision, "xid-2c8");
    assert_eq!(parsed.images[1].name, name(selected[0].sha256));
    assert_eq!(parsed.images[1].target.driver, TARGET.driver);
    // An older manifest alone still hands off as it was.
    let alone = handoff_manifest(Some(&older), &[]).unwrap();
    assert_eq!(
        super::super::Manifest::parse(&alone).unwrap().images.len(),
        1
    );
}

const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

static SYNTHETIC: Artifact = Artifact {
    source: "synthetic",
    revision: "v1",
    member: "regulatory.db",
    length: 3,
    sha256: ABC,
};

fn synthetic_pin(request: &Request) -> Option<&'static Artifact> {
    (request.name == "regulatory.db").then_some(&SYNTHETIC)
}

fn stored(name: &'static str, bytes: &[u8]) -> &'static Catalog {
    use stela_crypto::{Sha256, digest::Digest};
    Box::leak(Box::new(
        Catalog::from_handoff(alloc::vec![Resource {
            name,
            target: TARGET,
            provenance: Provenance {
                source: "synthetic",
                revision: "v1",
                member: "regulatory.db",
                license: "licenses/x.txt",
            },
            expected_length: bytes.len(),
            expected_sha256: Sha256::digest(bytes).into(),
            bytes: bytes.to_vec(),
        }])
        .unwrap(),
    ))
}

const REQUEST: Requirement<'static> = Requirement {
    name: "regulatory.db",
    target: Target {
        driver: "wifi-regulatory",
        hardware: "wireless-regdb",
        revision: "v20",
        board: None,
    },
    minimum_bytes: 3,
};

#[test]
fn a_drivers_exact_request_gets_the_bundle_file_its_recipe_pins() {
    let name: &'static str = Box::leak(name(ABC).into_boxed_str());
    let catalog = stored(name, b"abc");
    let provider = BundleProvider::with_pins(catalog, synthetic_pin);
    for _ in 0..2 {
        let image = provider.load(REQUEST).unwrap();
        assert_eq!(image.name(), "regulatory.db");
        assert_eq!(image.target(), REQUEST.target);
        assert_eq!(image.bytes(), b"abc");
        assert_eq!(image.provenance().member, "regulatory.db");
    }
    // Bound once, then found again.
    assert_eq!(provider.bound.borrow().len(), 1);
    // A request longer than the file is refused under its own name.
    let long = Requirement {
        minimum_bytes: 4,
        ..REQUEST
    };
    let error = BundleProvider::with_pins(catalog, synthetic_pin)
        .load(long)
        .unwrap_err();
    assert!(
        matches!(error.kind, ErrorKind::Truncated { .. }),
        "{error:?}"
    );
    assert_eq!(error.name.as_str(), Some("regulatory.db"));
    // A request no pin names stays missing.
    let other = Requirement {
        name: "vendor/unpinned.bin",
        ..REQUEST
    };
    assert_eq!(provider.load(other).unwrap_err().kind, ErrorKind::Missing);
}

#[test]
fn a_stored_file_whose_digest_is_not_the_pin_is_never_bound() {
    // The real pin for the database, and a file stored under its name whose
    // bytes are something else.
    let pin = recipes::REGULATORY[0].image;
    let name: &'static str = Box::leak(name(pin.sha256).into_boxed_str());
    let catalog = stored(name, b"not the database");
    let provider = BundleProvider::new(catalog);
    assert_eq!(
        provider
            .load(Requirement {
                minimum_bytes: 8,
                ..REQUEST
            })
            .unwrap_err()
            .kind,
        ErrorKind::Missing
    );
    assert!(provider.bound.borrow().is_empty());
}

#[test]
fn an_rtl8852cu_config_request_gets_the_linked_8761bu_config_under_its_own_name() {
    use stela_crypto::{Sha256, digest::Digest};
    // linux-firmware's six-byte empty config: magic, then no entries.
    let bytes = [0x55, 0xab, 0x23, 0x87, 0, 0];
    let pin = recipes::REALTEK_BLUETOOTH[2].image;
    assert_eq!(hex::encode(Sha256::digest(bytes)), pin.sha256);
    let name: &'static str = Box::leak(name(pin.sha256).into_boxed_str());
    let catalog: &'static Catalog = Box::leak(Box::new(
        Catalog::from_handoff(alloc::vec![Resource {
            name,
            target: TARGET,
            provenance: Provenance {
                source: pin.source,
                revision: pin.revision,
                member: pin.member,
                license: "licenses/rtlwifi.txt",
            },
            expected_length: bytes.len(),
            expected_sha256: Sha256::digest(bytes).into(),
            bytes: bytes.to_vec(),
        }])
        .unwrap(),
    ));
    let provider = BundleProvider::new(catalog);
    let request = Requirement {
        name: "rtl_bt/rtl8852cu_config.bin",
        target: Target {
            driver: "realtek-bluetooth-usb-epatch-v2",
            hardware: "usb:13d3:3612:0000",
            revision: "epatch-v2:hci-0c-000c:lmp-0c-8852:manufacturer-005d:register-8852-none:rom-00:security-00-00",
            board: None,
        },
        minimum_bytes: 6,
    };
    let image = provider.load(request).unwrap();
    assert_eq!(image.name(), "rtl_bt/rtl8852cu_config.bin");
    assert_eq!(image.target(), request.target);
    assert_eq!(image.bytes(), bytes);
    assert_eq!(image.provenance().member, "rtl_bt/rtl8761bu_config.bin");
}

#[test]
fn an_exact_binding_wins_over_the_bundle() {
    use stela_crypto::{Sha256, digest::Digest};
    let exact: &'static Catalog = Box::leak(Box::new(
        Catalog::from_handoff(alloc::vec![Resource {
            name: REQUEST.name,
            target: REQUEST.target,
            provenance: Provenance {
                source: "synthetic",
                revision: "v2",
                member: "regulatory.db",
                license: "CC0-1.0",
            },
            expected_length: 4,
            expected_sha256: Sha256::digest(b"abcd").into(),
            bytes: b"abcd".to_vec(),
        }])
        .unwrap(),
    ));
    let provider = BundleProvider::with_pins(exact, synthetic_pin);
    let image = provider.load(REQUEST).unwrap();
    assert_eq!(image.bytes(), b"abcd");
}

/// The ports named in a Cargo.toml line's feature list.
fn ports_of(line: &str) -> Ports {
    Ports {
        amd: line.contains("amdgpu-port\""),
        intel: line.contains("xe-port\""),
        i915: line.contains("i915-port\""),
    }
}

/// The line of `manifest` that starts with `start`.
fn line<'a>(manifest: &'a str, start: &str) -> &'a str {
    manifest
        .lines()
        .find(|line| line.starts_with(start))
        .unwrap_or_else(|| panic!("no line {start}"))
}

#[test]
fn the_boot_images_drivers_and_the_bundle_name_the_same_gpu_ports() {
    let boot = include_str!("../../../../stela-boot/Cargo.toml");
    let loader = include_str!("../../../Cargo.toml");
    let cli = include_str!("../../../../stela-cli/Cargo.toml");
    let release = include_str!("../../../../../.github/workflows/release.yml");
    // The boot's drivers and bundle without features: no port in any.
    let drivers = ports_of(line(boot, "stela-drivers = "));
    assert_eq!(drivers, Ports::NONE);
    assert_eq!(ports_of(line(boot, "stela-loader = ")), drivers);
    assert_eq!(ports_of(line(loader, "default = ")), drivers);
    // An image with amdgpu reads its firmware, and `stela`, which carries
    // that image outside a release, writes it.
    let amdgpu = line(boot, "amdgpu = ");
    assert!(amdgpu.contains("\"stela-drivers/amdgpu-port\""), "{amdgpu}");
    assert!(amdgpu.contains("\"stela-loader/amdgpu-port\""), "{amdgpu}");
    let port = line(cli, "amdgpu-port = ");
    assert!(port.contains("\"stela-loader/amdgpu-port\""), "{port}");
    assert!(line(cli, "default = ").contains("\"amdgpu-port\""));
    // The same for the Intel port: the image reads the firmware of each
    // driver its feature turns on, and `stela` writes it.
    let intel = line(boot, "intel = ");
    let of = |entries: &str, owner: &str| {
        ports_of(
            &entries
                .split(',')
                .filter(|entry| entry.contains(owner))
                .collect::<String>(),
        )
    };
    let driven = Ports {
        amd: false,
        intel: true,
        i915: true,
    };
    assert_eq!(of(intel, "stela-drivers/"), driven, "{intel}");
    assert_eq!(of(intel, "stela-loader/"), driven, "{intel}");
    assert_eq!(ports_of(line(cli, "intel-port = ")), driven);
    assert!(line(cli, "default = ").contains("\"intel-port\""));
    // The image `xtask boot build` makes outside a release turns both on.
    let features = include_str!("../../../../../xtask/src/boot.rs");
    assert!(features.contains("{ \"nvk\" } else { \"nvk,amdgpu,intel\" }"));
    // A release builds its image without the port (`STELA_RELEASE`, which
    // `xtask boot build` reads) and `stela` without its default features.
    assert!(release.contains("STELA_RELEASE: \"1\""));
    let built = release
        .lines()
        .find(|line| line.contains("cargo build") && line.contains("-p stela-cli"))
        .expect("the release builds stela");
    assert!(built.contains("--no-default-features"), "{built}");
}

#[test]
fn a_build_without_the_ports_bundles_none_of_their_firmware() {
    let amd = |member: &str| member.starts_with("amdgpu/");
    let intel = |member: &str| member.starts_with("i915/") || member.starts_with("xe/");
    let theirs = |member: &str| amd(member) || intel(member);
    let without_ports = objects_for(Ports::NONE);
    assert!(!without_ports.is_empty());
    assert!(
        without_ports
            .iter()
            .all(|artifact| !theirs(artifact.member))
    );
    assert!(
        families_for(Ports::NONE)
            .flat_map(|(_, recipes)| recipes.iter())
            .all(|recipe| !recipe.license.member.contains("amdgpu")
                && !recipe.license.member.ends_with("LICENSE.i915")
                && !recipe.license.member.ends_with("LICENSE.xe"))
    );
    // Their GPUs select nothing; the rest is as with the ports.
    let functions = [
        pci(0x1002, 0x13c0, 3),
        pci(0x8086, 0x7d55, 3),
        pci(0x10de, 0x2c02, 3),
    ];
    let without = select_for(&functions, Ports::NONE);
    assert!(
        without
            .wanted
            .iter()
            .all(|(artifact, _)| !theirs(artifact.member))
    );
    assert!(without.unknown.is_empty());
    assert!(
        without
            .wanted
            .iter()
            .any(|(artifact, _)| artifact.member.starts_with("nvidia/"))
    );
    // With the ports, as far as this build holds their recipes: a build
    // without a port has none to select.
    let with = select_for(&functions, Ports::ALL);
    assert_eq!(
        with.wanted.iter().any(|(artifact, _)| amd(artifact.member)),
        cfg!(feature = "amdgpu-port")
    );
    assert_eq!(
        with.wanted
            .iter()
            .any(|(artifact, _)| intel(artifact.member)),
        cfg!(any(feature = "xe-port", feature = "i915-port"))
    );
    // This build's bundle holds each port's files exactly when it has the
    // port.
    let built = objects();
    assert_eq!(
        built.iter().any(|artifact| amd(artifact.member)),
        Ports::BUILT.amd
    );
    assert_eq!(
        built.iter().any(|artifact| intel(artifact.member)),
        Ports::BUILT.intel || Ports::BUILT.i915
    );
}

#[test]
fn bundle_selects_8852c_for_c852_function() {
    let wanted = select(&[pci(0x10ec, 0xc852, 0x02)]);
    assert!(members(&wanted).contains(&"rtw89/rtw8852c_fw-2.bin"));
    assert!(wanted.unknown.is_empty());
    // A function of another device does not ask for it.
    let other = select(&[pci(0x10ec, 0xb852, 0x02)]);
    assert!(!members(&other).contains(&"rtw89/rtw8852c_fw-2.bin"));
}

#[test]
fn a_pci_function_is_read_from_its_configuration_header() {
    let mut header = [0u8; 64];
    header[..4].copy_from_slice(&[0xde, 0x10, 0xa0, 0x28]);
    header[9..12].copy_from_slice(&[0x00, 0x00, 0x03]);
    let gpu = Pci::from_header(0, 1, &header).unwrap();
    assert_eq!(
        gpu,
        Pci {
            segment: 0,
            bus: 1,
            vendor: 0x10de,
            device: 0x28a0,
            class: 0x03,
            bridge: None,
        }
    );
    // A type 1 header, multi-function bit set, names its buses.
    header[0x0e] = 0x81;
    header[0x18..0x1b].copy_from_slice(&[0, 2, 5]);
    assert_eq!(
        Pci::from_header(0, 0, &header).unwrap().bridge,
        Some((2, 5))
    );
    assert_eq!(Pci::from_header(0, 0, &header[..0x1a]), None);
}

#[test]
fn a_port_with_nothing_below_it_is_where_a_gpu_can_answer_later() {
    let below = |bus: u8| Pci {
        bus,
        ..pci(0x144d, 0xa80a, 0x01)
    };
    let functions = [
        port(1),
        below(1),
        // Nothing on bus 2.
        port(2),
        // No bus number of its own: it forwards nothing yet.
        Pci {
            bridge: Some((0, 0)),
            ..port(0)
        },
        // Bus 3 holds a function only on another segment.
        port(3),
        Pci {
            segment: 1,
            ..below(3)
        },
    ];
    let empty: Vec<_> = empty_ports(&functions)
        .map(|function| function.bridge)
        .collect();
    assert_eq!(empty, [Some((2, 2)), Some((3, 3))]);
}

/// The files of each chip Stela's NVIDIA driver runs, by recipe.
fn every_nvidia_chip_file() -> Vec<&'static str> {
    let mut files = Vec::new();
    let mut chips: Vec<&str> = (0..=u16::MAX).filter_map(recipes::nvidia_chip).collect();
    chips.dedup();
    assert!(chips.contains(&"ad107"));
    for chip in chips {
        let mut inventory = Inventory::default();
        recipes::require_gsp(&mut inventory, chip).unwrap();
        for selected in recipes::Plan::select(&inventory).unwrap().selections() {
            files.push(selected.recipe.image.member);
        }
    }
    files.sort_unstable();
    files.dedup();
    files
}

#[test]
fn a_gpu_the_firmware_left_without_power_gets_every_chips_files() {
    // A hybrid laptop: the integrated GPU answers, and its discrete GPU's
    // port has nothing below it while the GPU is in D3cold.
    let functions = [pci(0x8086, 0x46a6, 0x03), port(1)];
    let mut laptop = select_for(&functions, Ports::NONE);
    assert_eq!(members(&laptop), USB);
    assert_eq!(laptop.late.len(), 1);
    let late = &laptop.late[0];
    assert_eq!(late.family, "NVIDIA GSP-RM");
    assert!(late.why.contains("one of 1 PCI ports"), "{}", late.why);
    // Every NVIDIA file: 26 files, 150.6 MiB.
    assert_eq!((late.files.len(), late.bytes()), (26, 157_944_212));
    let left = laptop.take_late(Room {
        images: super::super::MAX_IMAGES,
        bytes: super::super::MAX_TOTAL_BYTES,
    });
    assert!(left.is_empty());
    assert!(laptop.late.is_empty());
    let wanted = members(&laptop);
    for file in every_nvidia_chip_file() {
        assert!(wanted.contains(&file), "{file}");
    }
    // With the USB files and an Intel Wi-Fi card's it stays well within
    // the handoff's images and bytes.
    assert!(laptop.wanted.len() + 8 < super::super::MAX_IMAGES);
    assert!(laptop.bytes() + 16 * 1024 * 1024 < super::super::MAX_TOTAL_BYTES);
    // With the AMD port, its files too.
    let amd = select_for(&functions, Ports::ALL);
    let families: Vec<_> = amd.late.iter().map(|late| late.family).collect();
    if cfg!(feature = "amdgpu-port") {
        assert_eq!(families, ["AMD GPU", "NVIDIA GSP-RM"]);
    } else {
        assert_eq!(families, ["NVIDIA GSP-RM"]);
    }
    // Without a census nothing is known: every family is late.
    let unseen = select_without_census(Ports::NONE);
    assert_eq!(members(&unseen), USB);
    assert_eq!(unseen.late.len(), 1);
    assert_eq!(unseen.late[0].files.len(), 26);
}

#[test]
fn a_visible_gpu_or_no_empty_port_reads_no_late_files() {
    // A supported NVIDIA GPU answered: its files only, beside an empty port.
    let desktop = select_for(&[pci(0x10de, 0x2c02, 0x03), port(2)], Ports::NONE);
    assert!(desktop.late.is_empty());
    // An AMD GPU with pinned files keeps the AMD family out, not NVIDIA's.
    let amd = select_for(&[pci(0x1002, 0x7550, 0x03), port(2)], Ports::ALL);
    let families: Vec<_> = amd.late.iter().map(|late| late.family).collect();
    assert_eq!(families, ["NVIDIA GSP-RM"]);
    // An NVIDIA chip no recipe covers drives nothing: a second GPU may
    // still answer late.
    let pascal = select_for(&[pci(0x10de, 0x1b80, 0x03), port(2)], Ports::NONE);
    assert_eq!(pascal.late.len(), 1);
    // No port with nothing below it: nothing can answer later.
    let below = Pci {
        bus: 2,
        ..pci(0x8086, 0x2725, 0x02)
    };
    let full = select_for(&[pci(0x8086, 0x46a6, 0x03), port(2), below], Ports::NONE);
    assert!(full.late.is_empty());
}

/// A Ryzen desktop: its integrated GPU behind the processor's bridge, two
/// empty PCIe ports, and an RX 9060 XT behind its card's own switch.
fn desktop_with_an_amd_card() -> Vec<Pci> {
    let bridge = |vendor, bus, secondary, subordinate| Pci {
        bus,
        vendor,
        bridge: Some((secondary, subordinate)),
        ..port(secondary)
    };
    vec![
        bridge(0x1022, 0, 1, 3),
        bridge(0x1002, 1, 2, 3),
        bridge(0x1002, 2, 3, 3),
        Pci {
            bus: 3,
            ..pci(0x1002, 0x7590, 0x03)
        },
        port(4),
        port(5),
        bridge(0x1022, 0, 6, 6),
        Pci {
            bus: 6,
            ..pci(0x1002, 0x1638, 0x03)
        },
    ]
}

fn late_families(selection: &Selection) -> Vec<&'static str> {
    selection.late.iter().map(|late| late.family).collect()
}

#[cfg(feature = "amdgpu-port")]
#[test]
fn a_desktop_with_an_amd_card_leaves_nvidia_s_files_out_when_asked() {
    let functions = desktop_with_an_amd_card();
    let mut selection = select_for(&functions, Ports::ALL);
    let wanted = selection.wanted.len();
    assert_eq!(late_families(&selection), ["NVIDIA GSP-RM"]);
    let left = selection
        .leave_out_late_nvidia(&functions, true, |_| true)
        .unwrap();
    assert_eq!((left.files.len(), left.bytes()), (26, 157_944_212));
    assert!(selection.late.is_empty());
    // What the PC's own devices need is untouched.
    assert_eq!(selection.wanted.len(), wanted);
}

#[test]
fn nvidia_s_files_stay_unless_a_whole_amd_card_answers_on_a_desktop() {
    let functions = desktop_with_an_amd_card();
    let kept = |functions: &[Pci], ports, desktop, held: &dyn Fn(&Artifact) -> bool| {
        let mut selection = select_for(functions, ports);
        let before = late_families(&selection);
        assert!(before.contains(&"NVIDIA GSP-RM"));
        assert!(
            selection
                .leave_out_late_nvidia(functions, desktop, held)
                .is_none()
        );
        assert_eq!(late_families(&selection), before);
    };
    // A laptop, or a PC whose firmware does not say what it is.
    kept(&functions, Ports::ALL, false, &|_| true);
    // A file of the card's is not on the USB.
    kept(&functions, Ports::ALL, true, &|file| {
        !file.member.starts_with("amdgpu/")
    });
    // A build without the AMD port.
    kept(&functions, Ports::NONE, true, &|_| true);
    // The integrated GPU alone, as a hybrid laptop shows it.
    let integrated: Vec<Pci> = functions
        .iter()
        .copied()
        .filter(|function| function.vendor != 0x1002 || function.device == 0x1638)
        .collect();
    kept(&integrated, Ports::ALL, true, &|_| true);
    // An NVIDIA GPU no recipe covers answers beside the card.
    let mut pascal = functions.clone();
    pascal.push(pci(0x10de, 0x1b80, 0x03));
    kept(&pascal, Ports::ALL, true, &|_| true);
    // An Intel GPU is not the card this asks for.
    kept(
        &[pci(0x8086, 0x46a6, 0x03), port(1)],
        Ports::ALL,
        true,
        &|_| true,
    );
}

#[test]
fn the_nvidia_notice_claims_no_more_than_the_census_shows() {
    let below = |bus: u8| Pci {
        bus,
        ..pci(0x8086, 0x2725, 0x02)
    };
    let intel = pci(0x8086, 0x46a6, 0x03);
    let pascal = pci(0x10de, 0x1b80, 0x03);
    // A supported NVIDIA GPU answers: nothing to say, empty ports or not.
    assert_eq!(
        nvidia_notice(&[pci(0x10de, 0x2c02, 0x03), port(2)]),
        NvidiaNotice::Driven
    );
    assert_eq!(
        nvidia_notice(&[pascal, pci(0x10de, 0x2c02, 0x03)]),
        NvidiaNotice::Driven
    );
    // Every port has something below it: what the census shows is final.
    assert_eq!(
        nvidia_notice(&[intel, port(2), below(2)]),
        NvidiaNotice::Absent
    );
    assert_eq!(nvidia_notice(&[]), NvidiaNotice::Absent);
    assert_eq!(
        nvidia_notice(&[pascal, port(2), below(2)]),
        NvidiaNotice::NotDriven
    );
    // A hybrid laptop whose GPU is in D3cold: its port shows nothing below
    // it, and only the engine's power-on can tell.
    assert_eq!(nvidia_notice(&[intel, port(1)]), NvidiaNotice::NotYet);
    // A second, supported GPU may still answer behind an empty port.
    assert_eq!(nvidia_notice(&[pascal, port(2)]), NvidiaNotice::NotYet);
    // A port without a bus number of its own forwards nothing yet.
    let unnumbered = Pci {
        bridge: Some((0, 0)),
        ..port(0)
    };
    assert_eq!(nvidia_notice(&[intel, unnumbered]), NvidiaNotice::Absent);
    // A function of another class or vendor is no NVIDIA display controller.
    assert_eq!(
        nvidia_notice(&[pci(0x10de, 0x2c02, 0x04), pci(0x1002, 0x7550, 0x03)]),
        NvidiaNotice::Absent
    );
}

#[test]
fn late_files_are_read_whole_by_family_within_the_handoffs_room() {
    let functions = [pci(0x8086, 0x46a6, 0x03), port(1)];
    let usb = select(&[]);
    // With the AMD port, whose family is the first late one.
    #[cfg(feature = "amdgpu-port")]
    {
        let mut tight = select_for(&functions, Ports::ALL);
        let amd = tight.late[0].bytes();
        let amd_files = tight.late[0].files.len();
        // What the PC's own functions want, the Intel GPU's files with the
        // Intel port among them, comes before any late family.
        let (wanted, bytes) = (tight.wanted.len(), tight.bytes());
        // Room for the AMD files but not NVIDIA's: AMD's are taken whole and
        // NVIDIA's left out whole.
        let left = tight.take_late(Room {
            images: wanted + amd_files + 1,
            bytes: bytes + amd + 1,
        });
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].family, "NVIDIA GSP-RM");
        assert_eq!(tight.wanted.len(), wanted + amd_files);
        assert!(
            tight
                .wanted
                .iter()
                .all(|(artifact, _)| !artifact.member.starts_with("nvidia/"))
        );
    }
    // One image short: nothing of a family is taken.
    let mut short = select_for(&functions, Ports::NONE);
    let files = short.late[0].files.len();
    let left = short.take_late(Room {
        images: usb.wanted.len() + files - 1,
        bytes: usize::MAX,
    });
    assert_eq!(left.len(), 1);
    assert_eq!(members(&short), USB);
}

#[test]
fn the_engine_learns_what_became_of_each_bundle_file_before_the_exit() {
    let files: Vec<_> = complete().into_iter().take(5).collect();
    let bytes = manifest(&files).unwrap();
    let bundle = Bundle::parse(&bytes).unwrap();
    let digests: Vec<&str> = files.iter().map(|(object, _)| object.sha256).collect();
    let states = [
        Held::Read,
        Held::Missing,
        Held::Failed,
        Held::NoRoom,
        Held::Unread,
    ];
    let record = held_record(&bundle, |sha256| {
        states[digests.iter().position(|seen| *seen == sha256).unwrap()]
    });
    assert_eq!(record.len(), 5 * 67);
    for (digest, state) in digests.iter().zip(states) {
        assert_eq!(held(Some(&record), digest), state);
    }
    // A file the bundle does not hold, and a boot that found no bundle.
    let other = complete().last().unwrap().0.sha256;
    assert_eq!(held(Some(&record), other), Held::Lacks);
    assert_eq!(held(Some(&[]), other), Held::Lacks);
    assert_eq!(held(None, digests[0]), Held::NoBundle);
    // A damaged line is no state.
    let mut damaged = record.clone();
    damaged[65] = b'x';
    assert_eq!(held(Some(&damaged), digests[0]), Held::Lacks);
}

#[test]
fn a_gpu_lacking_files_is_told_why_in_the_order_a_user_can_act_on() {
    use Held::*;
    // Any file the USB lacks: `stela repair` is the answer.
    assert_eq!(Absent::of([Unread, Lacks, Failed]), Absent::NotOnUsb);
    assert_eq!(Absent::of([NoBundle]), Absent::NotOnUsb);
    // Named by the manifest and absent from its volume: the USB lacks it
    // too, not a read of a file it holds. A Dell laptop's stick had every
    // GSP-RM file listed and none on the volume, and the screen said the
    // USB held the firmware and reading it failed.
    assert_eq!(Absent::of([Missing; 4]), Absent::NotOnUsb);
    assert_eq!(Absent::of([Read, Failed, Missing]), Absent::NotOnUsb);
    // On the USB, and a read failed.
    assert_eq!(Absent::of([Unread, Failed]), Absent::ReadFailed);
    // On the USB and not read: the GPU answered after the firmware's exit.
    assert_eq!(Absent::of([Unread, NoRoom]), Absent::AnsweredLate);
    assert_eq!(Absent::of([Unread]), Absent::AnsweredLate);
}

/// A stick set up by an image with the AMD and Intel ports holds their files
/// too: 508 files (`BUILT_BUNDLE` in `stela-cli`), in a manifest past the 128
/// KiB and 256 files an NVIDIA image once read. This build's own files, the GSP-RM images among them, are found by
/// their digests beside the others.
#[test]
fn a_stick_with_another_ports_files_still_gives_this_build_its_own() {
    const FILES: usize = 508;
    let own = complete();
    let object =
        |sha256: &str, length: usize, source: &str, revision: &str, member: &str, license: &str| {
            serde_json::json!({"path":object_path(sha256),"sha256":sha256,"length":length,
            "source":source,"revision":revision,"member":member,"license":notice_path(license)})
        };
    let mut objects: Vec<_> = own
        .iter()
        .map(|(file, notice)| {
            object(
                file.sha256,
                file.length,
                file.source,
                file.revision,
                file.member,
                notice.sha256,
            )
        })
        .collect();
    // The ports' files, named as amdgpu's are, under the first notice.
    let notice = own[0].1;
    for index in 0..FILES - own.len() {
        let sha256 = format!("{:032x}{:032x}", 0xa11d_0000_u64 + index as u64, index);
        let member = format!(
            "amdgpu/gc_11_0_{}_imu_kicker_firmware_{index:03}.bin",
            index % 10
        );
        objects.push(object(
            &sha256,
            300_000,
            "linux-firmware",
            "1987bb20",
            &member,
            notice.sha256,
        ));
    }
    let mut notices: Vec<&Artifact> = Vec::new();
    for (_, notice) in &own {
        if !notices.iter().any(|seen| seen.sha256 == notice.sha256) {
            notices.push(notice);
        }
    }
    let notices: Vec<_> = notices
        .iter()
        .map(|notice| {
            serde_json::json!({"path":notice_path(notice.sha256),"sha256":notice.sha256,
                "length":notice.length,"source":notice.source,"revision":notice.revision,
                "member":notice.member})
        })
        .collect();
    let bytes = serde_json::to_vec_pretty(
        &serde_json::json!({"schema":1,"objects":objects,"notices":notices}),
    )
    .unwrap();
    assert!(bytes.len() > 128 * 1024, "{}", bytes.len());
    let bundle = Bundle::parse(&bytes).unwrap();
    assert_eq!(bundle.objects.len(), FILES);
    for (file, _) in &own {
        assert!(
            bundle
                .objects
                .iter()
                .any(|object| object.sha256 == file.sha256),
            "{}",
            file.member
        );
    }
    assert!(recipes::GSP.iter().all(|recipe| {
        bundle
            .objects
            .iter()
            .any(|object| object.sha256 == recipe.image.sha256)
    }));
    // A manifest past the limit is still refused.
    assert!(Bundle::parse(&vec![b' '; MAX_MANIFEST_BYTES + 1]).is_err());
}
