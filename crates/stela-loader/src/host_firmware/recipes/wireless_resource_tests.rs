//! Provisioning selectors preserve synthetic test observations and exact pins.
use super::*;
use alloc::format;

fn request(driver: &str, name: &str, hardware: &str, revision: &str) -> Request {
    Request {
        name: name.into(),
        target: super::super::requirements::Identity {
            driver: driver.into(),
            hardware: hardware.into(),
            revision: revision.into(),
            board: None,
        },
        minimum_bytes: 1,
    }
}

fn select(requests: &[Request]) -> Result<Plan, Error> {
    let mut inventory = Inventory::default();
    for request in requests {
        inventory.observe(request.view())?;
    }
    Plan::select(&inventory)
}

#[test]
fn rtl8822c_normal_and_wow_keep_each_exact_observation_and_share_the_notice() {
    for device in ["c822", "c82f"] {
        let hardware = format!("pci:10ec:{device}:subsys:1a3b:3750:rev:01");
        let requests = [
            request(
                "realtek-wifi",
                "rtw88/rtw8822c_fw.bin",
                &hardware,
                "syscfg1-00003000:cut-03",
            ),
            request(
                "realtek-wifi",
                "rtw88/rtw8822c_wow_fw.bin",
                &hardware,
                "syscfg1-00003000:cut-03",
            ),
        ];
        let plan = select(&requests).unwrap();
        assert_eq!(plan.selections().len(), 2);
        for (selected, request) in plan.selections().iter().zip(requests.iter()) {
            assert_eq!(&selected.request, request);
            assert_eq!(selected.recipe.image.member, request.name);
            assert_eq!(selected.recipe.image.revision, WIFI_FIRMWARE_REVISION);
        }
        assert_eq!(plan.artifacts().len(), 3);
        assert_eq!(plan.selections()[1].recipe.image.length, 145224);
    }
}

#[test]
fn rtl8852b_uses_its_original_cut_field_without_rtw88_test_chip_policy() {
    for device in ["b852", "b85b"] {
        for (raw, cut) in [
            (0x00000000u32, 0),
            (0x00001000, 1),
            (0x00802000, 2),
            (0x0000f000, 15),
        ] {
            let hardware = format!("pci:10ec:{device}:subsys:17aa:1234:rev:02");
            let revision = format!("syscfg1-{raw:08x}:cut-{cut:02x}");
            let request = request(
                "realtek-wifi",
                "rtw89/rtw8852b_fw-2.bin",
                &hardware,
                &revision,
            );
            let plan = select(core::slice::from_ref(&request)).unwrap();
            assert_eq!(plan.selections()[0].request, request);
            assert_eq!(plan.selections()[0].recipe.image.length, 1554594);
            assert_eq!(plan.selections()[0].recipe.license, &REALTEK_WIFI_LICENSE);
            assert_eq!(plan.artifacts().len(), 2);
        }
    }
}

#[test]
fn realtek_resources_do_not_cross_chip_names_versions_or_inconsistent_observations() {
    let valid = request(
        "realtek-wifi",
        "rtw89/rtw8852b_fw-2.bin",
        "pci:10ec:b852:subsys:17aa:1234:rev:02",
        "syscfg1-00001000:cut-01",
    );
    for (field, value) in [
        ("name", "rtw89/rtw8852b_fw-1.bin"),
        ("name", "rtw89/rtw8852b_fw.bin"),
        ("name", "rtw88/rtw8822c_fw.bin"),
        ("name", "rtw88/rtw8822c_wow_fw.bin"),
        ("hardware", "pci:10ec:c822:subsys:17aa:1234:rev:02"),
        ("hardware", "pci:8086:b852:subsys:17aa:1234:rev:02"),
        ("hardware", "pci:10ec:b85c:subsys:17aa:1234:rev:02"),
        ("hardware", "pci:10ec:b852:subsys:17aa:1234:rev:zz"),
        ("revision", "syscfg1-00001000:cut-02"),
        ("revision", "syscfg1-ffffffff:cut-0f"),
        ("revision", "observed"),
        ("driver", "wifi-intel"),
        ("board", "unbound-board"),
    ] {
        let mut changed = valid.clone();
        match field {
            "name" => changed.name = value.into(),
            "hardware" => changed.target.hardware = value.into(),
            "revision" => changed.target.revision = value.into(),
            "driver" => changed.target.driver = value.into(),
            "board" => changed.target.board = Some(value.into()),
            _ => unreachable!(),
        }
        assert!(select(&[changed]).is_err(), "{field}: {value}");
    }
    let test_silicon = request(
        "realtek-wifi",
        "rtw88/rtw8822c_wow_fw.bin",
        "pci:10ec:c822:subsys:17aa:1234:rev:02",
        "syscfg1-00801000:cut-01",
    );
    assert!(select(&[test_silicon]).is_err());
}

#[test]
fn signed_regdb_resources_keep_the_observed_global_target_and_immutable_commit() {
    let requests = [
        request("wifi-regulatory", "regulatory.db", "wireless-regdb", "v20"),
        request(
            "wifi-regulatory",
            "regulatory.db.p7s",
            "wireless-regdb",
            "v20",
        ),
    ];
    let plan = select(&requests).unwrap();
    assert_eq!(plan.selections().len(), 2);
    assert_eq!(plan.artifacts().len(), 3);
    for (selected, request) in plan.selections().iter().zip(requests.iter()) {
        assert_eq!(&selected.request, request);
        assert_eq!(selected.recipe.image.revision, WIRELESS_REGDB_REVISION);
        assert_eq!(selected.recipe.license.revision, WIRELESS_REGDB_REVISION);
    }
    assert_eq!(plan.selections()[1].recipe.image.length, 1085);
    // Existing database-only observations are not rewritten as invented requests.
    assert_eq!(select(&requests[..1]).unwrap().selections().len(), 1);
    for (driver, hardware, revision) in [
        ("wifi-intel", "wireless-regdb", "v20"),
        ("wifi-regulatory", "pci:10ec:b852", "v20"),
        ("wifi-regulatory", "wireless-regdb", "v19"),
    ] {
        let changed = request(driver, "regulatory.db.p7s", hardware, revision);
        assert!(select(&[changed]).is_err());
    }
}

#[cfg(feature = "std")]
#[test]
#[ignore = "oracle: STELA_WIRELESS_PROVISIONING_EVIDENCE"]
fn approved_downloads_match_recipe_and_license_content_pins() {
    let root =
        std::path::PathBuf::from(std::env::var("STELA_WIRELESS_PROVISIONING_EVIDENCE").unwrap());
    // REALTEK_WIFI[2], [3] and [4] are rtw89/rtw8852b_fw-2.bin,
    // rtw89/rtw8852c_fw-2.bin and rtw88/rtw8821c_fw.bin.
    for (recipe, directory) in [
        (&REALTEK_WIFI[1], "linux-firmware"),
        (&REALTEK_WIFI[2], "linux-firmware"),
        (&REALTEK_WIFI[3], "linux-firmware"),
        (&REALTEK_WIFI[4], "linux-firmware"),
        (&REGULATORY[1], "wireless-regdb"),
    ] {
        let image = std::fs::read(root.join(directory).join(recipe.image.member)).unwrap();
        let license = std::fs::read(root.join(directory).join(recipe.license.member)).unwrap();
        recipe.image.verify(&image).unwrap();
        recipe.license.verify(&license).unwrap();
        let mut altered = image;
        altered[0] ^= 1;
        assert!(recipe.image.verify(&altered).is_err());
    }
}

#[test]
fn a_wifi_network_requires_the_database_and_a_mediatek_chips_two_images() {
    for (vendor, device, chip) in [
        (0x14c3, 0x7961, "7961"),
        (0x14c3, 0x0608, "7961"),
        (0x14c3, 0x7922, "7922"),
        (0x14c3, 0x0616, "7922"),
        // ITTIM's MT7922 takes MediaTek's MT7922 images.
        (0x0b48, 0x7922, "7922"),
        (0x14c3, 0x7925, "7925"),
        (0x14c3, 0x0717, "7925"),
    ] {
        let mut inventory = Inventory::default();
        require_regulatory(&mut inventory).unwrap();
        assert!(require_wifi(&mut inventory, vendor, device).unwrap());
        let plan = Plan::select(&inventory).unwrap();
        assert_eq!(plan.selections().len(), 3, "{device:#x}");
        for selection in &plan.selections()[1..] {
            assert_eq!(selection.request.target.driver, "wifi-mt792x");
            assert_eq!(
                selection.request.target.hardware,
                format!("pci:14c3:{chip}")
            );
            assert_eq!(selection.request.target.revision, "linux-firmware");
            assert_eq!(selection.recipe.image.member, selection.request.name);
        }
    }
    // Ethernet controllers, Wi-Fi chips no driver here runs, and RTL8852B,
    // whose driver loads no image, have none.
    let mut inventory = Inventory::default();
    for (vendor, device) in [
        (0x8086, 0x125c),
        (0x8086, 0x15f3),
        (0x10ec, 0x8168),
        (0x14c3, 0x7663),
        (0x8086, 0x2526),
        (0x8086, 0x24fd),
        (0x10ec, 0xb852),
        (0x10ec, 0xb822),
        (0x17cb, 0x1103),
    ] {
        assert!(!require_wifi(&mut inventory, vendor, device).unwrap());
    }
    assert!(inventory.requests().is_empty());
}

#[test]
fn a_wifi_network_requires_an_rtl8822cs_image_under_the_chips_binding() {
    for device in [0xc822, 0xc82f] {
        let mut inventory = Inventory::default();
        assert!(require_wifi(&mut inventory, 0x10ec, device).unwrap());
        let plan = Plan::select(&inventory).unwrap();
        assert_eq!(plan.selections().len(), 1);
        let selection = &plan.selections()[0];
        assert_eq!(selection.request.name, "rtw88/rtw8822c_fw.bin");
        assert_eq!(selection.request.target.driver, "realtek-wifi");
        assert_eq!(selection.request.target.hardware, "pci:10ec:c822");
        assert_eq!(selection.request.target.revision, "linux-firmware");
        assert_eq!(selection.recipe.image.member, "rtw88/rtw8822c_fw.bin");
    }
    // The chip binding holds the RTL8822C's images alone.
    for (name, hardware, revision) in [
        ("rtw89/rtw8852b_fw-2.bin", "pci:10ec:c822", "linux-firmware"),
        ("rtw88/rtw8822c_fw.bin", "pci:10ec:c822", "observed"),
        ("rtw88/rtw8822c_fw.bin", "pci:10ec:b852", "linux-firmware"),
    ] {
        assert!(select(&[request("realtek-wifi", name, hardware, revision)]).is_err());
    }
}

#[test]
fn a_wifi_network_requires_every_image_an_intel_device_can_select() {
    for (device, names) in [
        (0x3165, &["iwlwifi-7265D-29.ucode"][..]),
        (0x3166, &["iwlwifi-7265D-29.ucode"][..]),
        (0x2723, &["iwlwifi-cc-a0-77.ucode"][..]),
        (
            0x2725,
            &["iwlwifi-ty-a0-gf-a0-89.ucode", "iwlwifi-ty-a0-gf-a0.pnvm"][..],
        ),
        (
            0x272b,
            &["iwlwifi-gl-c0-fm-c0-c106.ucode", "iwlwifi-gl-c0-fm-c0.pnvm"][..],
        ),
        (
            0xa0f0,
            &[
                "iwlwifi-Qu-b0-hr-b0-77.ucode",
                "iwlwifi-Qu-c0-hr-b0-77.ucode",
                "iwlwifi-QuZ-a0-hr-b0-77.ucode",
                "iwlwifi-Qu-b0-jf-b0-77.ucode",
                "iwlwifi-Qu-c0-jf-b0-77.ucode",
                "iwlwifi-QuZ-a0-jf-b0-77.ucode",
            ][..],
        ),
        (
            0x51f0,
            &[
                "iwlwifi-so-a0-hr-b0-89.ucode",
                "iwlwifi-so-a0-jf-b0-77.ucode",
                "iwlwifi-so-a0-gf-a0-89.ucode",
                "iwlwifi-so-a0-gf-a0.pnvm",
                "iwlwifi-ma-b0-gf-a0-89.ucode",
                "iwlwifi-ma-b0-gf-a0.pnvm",
            ][..],
        ),
        (
            0x7740,
            &[
                "iwlwifi-bz-b0-fm-c0-c106.ucode",
                "iwlwifi-bz-b0-fm-c0.pnvm",
                "iwlwifi-bz-b0-gf-a0-100.ucode",
                "iwlwifi-bz-b0-gf-a0.pnvm",
                "iwlwifi-bz-b0-hr-b0-100.ucode",
                "iwlwifi-bz-b0-hr-b0.pnvm",
            ][..],
        ),
        (0xe440, &["iwlwifi-sc-a0-fm-c0-c106.ucode"][..]),
    ] {
        let mut inventory = Inventory::default();
        assert!(require_wifi(&mut inventory, 0x8086, device).unwrap());
        let plan = Plan::select(&inventory).unwrap();
        let selected: Vec<_> = plan
            .selections()
            .iter()
            .map(|selection| {
                assert_eq!(selection.request.target.driver, "wifi-intel");
                assert_eq!(
                    selection.request.target.hardware,
                    format!("pci:8086:{device:04x}")
                );
                assert_eq!(selection.request.target.revision, "linux-firmware");
                assert_eq!(
                    selection.recipe.image.member,
                    format!("intel/iwlwifi/{}", selection.request.name)
                );
                selection.request.name.as_str()
            })
            .collect();
        assert_eq!(selected, names, "{device:04x}");
    }
    // Every device the driver lists has pinned files; each plan selects.
    let mut listed = 0;
    for device in 0..=u16::MAX {
        let mut inventory = Inventory::default();
        if require_wifi(&mut inventory, 0x8086, device).unwrap() {
            listed += 1;
            Plan::select(&inventory).unwrap();
        }
    }
    assert_eq!(listed, 28);
}

const RTL8852C_IMAGE: &str = "rtw89/rtw8852c_fw-2.bin";

#[test]
fn c852_request_selects_8852c_firmware() {
    let observed = request(
        "realtek-wifi",
        RTL8852C_IMAGE,
        "pci:10ec:c852:subsys:1a3b:5603:rev:01",
        "syscfg1-XXXXXXXX:cut-00",
    );
    // The placeholder is not hex: only a real observation selects.
    assert!(select(core::slice::from_ref(&observed)).is_err());
    for (raw, cut) in [(0x0000_0000u32, 0u32), (0x0000_2000, 2), (0x0080_a000, 10)] {
        let observed = request(
            "realtek-wifi",
            RTL8852C_IMAGE,
            "pci:10ec:c852:subsys:1a3b:5603:rev:01",
            &format!("syscfg1-{raw:08x}:cut-{cut:02x}"),
        );
        let plan = select(core::slice::from_ref(&observed)).unwrap();
        let selected = &plan.selections()[0];
        assert_eq!(selected.request, observed);
        assert_eq!(selected.recipe.image.member, RTL8852C_IMAGE);
        assert_eq!(selected.recipe.image.length, 2644326);
        assert_eq!(
            selected.recipe.image.sha256,
            "916e87d1470bce5400712f53d419ae68a0f44d858670c57e118d4f0b1d89c5b4"
        );
        assert_eq!(selected.recipe.image.revision, WIFI_FIRMWARE_REVISION);
        assert_eq!(selected.recipe.license, &REALTEK_WIFI_LICENSE);
        assert_eq!(plan.artifacts().len(), 2);
    }
    // Nothing but the 8852C's own container, and a consistent observation.
    for (name, hardware, revision) in [
        (
            "rtw89/rtw8852b_fw-2.bin",
            "pci:10ec:c852:subsys:1a3b:5603:rev:01",
            "syscfg1-00002000:cut-02",
        ),
        (
            "rtw89/rtw8852c_fw-1.bin",
            "pci:10ec:c852:subsys:1a3b:5603:rev:01",
            "syscfg1-00002000:cut-02",
        ),
        (
            RTL8852C_IMAGE,
            "pci:10ec:c852:subsys:1a3b:5603:rev:01",
            "syscfg1-00002000:cut-03",
        ),
        (
            RTL8852C_IMAGE,
            "pci:10ec:c853:subsys:1a3b:5603:rev:01",
            "syscfg1-00002000:cut-02",
        ),
    ] {
        assert!(select(&[request("realtek-wifi", name, hardware, revision)]).is_err());
    }
}

#[test]
fn c852_chip_binding_falls_back() {
    let observed = request(
        "realtek-wifi",
        RTL8852C_IMAGE,
        "pci:10ec:c852",
        "linux-firmware",
    );
    let plan = select(core::slice::from_ref(&observed)).unwrap();
    assert_eq!(plan.selections()[0].request, observed);
    assert_eq!(plan.selections()[0].recipe.image.member, RTL8852C_IMAGE);
    // The binding holds the 8852C's file alone, and only under its own words.
    for (name, hardware, revision) in [
        ("rtw89/rtw8852b_fw-2.bin", "pci:10ec:c852", "linux-firmware"),
        (RTL8852C_IMAGE, "pci:10ec:c852", "observed"),
        (RTL8852C_IMAGE, "pci:10ec:b852", "linux-firmware"),
    ] {
        assert!(select(&[request("realtek-wifi", name, hardware, revision)]).is_err());
    }
}

/// The Realtek USB Bluetooth driver's requests for a stock-ROM RTL8852CU
/// at 13d3:3612 of ROM version `rom`, built as its `initialize` builds
/// them: each image in btrtl's order with the config under its target.
fn rtl8852cu_requests(rom: u8, security: [u8; 2]) -> Vec<Request> {
    rtl8852cu_requests_with(rom, security, 0x8852)
}

/// [`rtl8852cu_requests`] with the RTL_CHIP_SUBVER register reading `register`.
fn rtl8852cu_requests_with(rom: u8, security: [u8; 2], register: u16) -> Vec<Request> {
    use stela_drivers::usb::bluetooth::realtek::{Identity, LocalVersion, Project, UsbIdentity};
    let identity = Identity {
        usb: UsbIdentity {
            vendor: 0x13d3,
            product: 0x3612,
            revision: 0,
        },
        version: LocalVersion {
            raw: [0, 0x0c, 0x0c, 0, 0x0c, 0x5d, 0, 0x52, 0x88],
        },
        register_subversion: register,
        register_revision: None,
        rom_version: rom,
        security,
        project: Project::Rtl8852Cu,
    };
    let hardware = identity.usb.hardware_label();
    let mut requests = Vec::new();
    for &(name, container) in identity.firmware_images() {
        let revision = identity.revision_label_for(container);
        let target = identity.target(container, &hardware, &revision);
        for name in [name, identity.configuration_name()] {
            requests.push(request(target.driver, name, &hardware, &revision));
        }
    }
    requests
}

#[test]
fn rtl8852cu_bluetooth_requests_bind_btrtls_two_images_and_the_linked_config() {
    for rom in [0, 1] {
        let requests = rtl8852cu_requests(rom, [0, 0x5a]);
        let plan = select(&requests).unwrap();
        assert_eq!(
            plan.selections()
                .iter()
                .map(|selection| (
                    selection.request.name.as_str(),
                    selection.recipe.image.member
                ))
                .collect::<Vec<_>>(),
            [
                ("rtl_bt/rtl8852cu_fw_v2.bin", "rtl_bt/rtl8852cu_fw_v2.bin"),
                ("rtl_bt/rtl8852cu_config.bin", "rtl_bt/rtl8761bu_config.bin"),
                ("rtl_bt/rtl8852cu_fw.bin", "rtl_bt/rtl8852cu_fw.bin"),
                ("rtl_bt/rtl8852cu_config.bin", "rtl_bt/rtl8761bu_config.bin"),
            ]
        );
        for selection in plan.selections() {
            assert_eq!(selection.recipe.image.revision, WIFI_FIRMWARE_REVISION);
            assert_eq!(
                selection.recipe.license.member,
                "LICENSES/LICENCE.rtlwifi_firmware.txt"
            );
        }
        // Three images, one notice.
        assert_eq!(plan.artifacts().len(), 4);
        assert_eq!(
            REALTEK_BLUETOOTH
                .iter()
                .map(|recipe| (recipe.image.member, recipe.image.length))
                .collect::<Vec<_>>(),
            [
                ("rtl_bt/rtl8852cu_fw_v2.bin", 112953),
                ("rtl_bt/rtl8852cu_fw.bin", 113336),
                ("rtl_bt/rtl8761bu_config.bin", 6),
                ("rtl_bt/rtl8761bu_fw.bin", 44484),
                ("rtl_bt/rtl8822b_fw.bin", 51176),
                ("rtl_bt/rtl8822b_config.bin", 14),
                ("rtl_bt/rtl8852bu_fw.bin", 129733),
            ]
        );
    }
    // A nonzero key, an image under the other container's driver, another
    // chip's readings or file, or no USB hardware binds nothing.
    let mut refused = rtl8852cu_requests(0, [1, 0]);
    let stock = rtl8852cu_requests(0, [0, 0]);
    let v2 = &stock[0];
    let swap = |driver: &str| Request {
        target: super::super::requirements::Identity {
            driver: driver.into(),
            ..v2.target.clone()
        },
        ..v2.clone()
    };
    refused.push(swap("realtek-bluetooth-usb-epatch-v1"));
    refused.push(Request {
        target: super::super::requirements::Identity {
            driver: "realtek-bluetooth-usb-epatch-v2".into(),
            ..stock[2].target.clone()
        },
        ..stock[2].clone()
    });
    refused.push(Request {
        name: "rtl_bt/rtl8852bu_fw.bin".into(),
        ..v2.clone()
    });
    refused.push(Request {
        target: super::super::requirements::Identity {
            revision: v2.target.revision.replace("hci-0c-000c", "hci-0b-000b"),
            ..v2.target.clone()
        },
        ..v2.clone()
    });
    refused.push(Request {
        target: super::super::requirements::Identity {
            revision: format!("{}:extra", v2.target.revision),
            ..v2.target.clone()
        },
        ..v2.clone()
    });
    refused.push(Request {
        target: super::super::requirements::Identity {
            hardware: "pci:10ec:c852".into(),
            ..v2.target.clone()
        },
        ..v2.clone()
    });
    for request in &refused {
        assert!(recipe(request).is_none(), "{request:?}");
    }
}

/// Every Realtek chip the driver takes gets its image and config from what
/// it reads of itself, and no chip gets another's.
#[test]
fn each_realtek_bluetooth_chip_binds_its_own_image_and_config() {
    let chips = [
        (
            "v1",
            "usb:0bda:8771:0200",
            "hci-0a-000b:lmp-0a-8761",
            "8761-none",
            "rtl8761bu",
            "rtl8761bu",
        ),
        (
            "v1",
            "usb:0b05:185c:0110",
            "hci-07-000b:lmp-07-8822",
            "8822-0002",
            "rtl8822b",
            "rtl8822b",
        ),
        (
            "v2",
            "usb:0bda:b85b:0000",
            "hci-0b-000b:lmp-0b-8852",
            "8852-none",
            "rtl8852bu",
            "rtl8761bu",
        ),
    ];
    for (index, (container, hardware, version, register, stem, config)) in
        chips.into_iter().enumerate()
    {
        let driver = format!("realtek-bluetooth-usb-epatch-{container}");
        let label = |register: &str| {
            format!(
                "epatch-{container}:{version}:manufacturer-005d:register-{register}:rom-01:security-00-00"
            )
        };
        let member = |name: &str, register: &str| {
            recipe(&request(&driver, name, hardware, &label(register)))
                .map(|recipe| recipe.image.member)
        };
        let image = format!("rtl_bt/{stem}_fw.bin");
        assert_eq!(member(&image, register), Some(image.as_str()));
        assert_eq!(
            member(&format!("rtl_bt/{stem}_config.bin"), register),
            Some(format!("rtl_bt/{config}_config.bin").as_str())
        );
        // An 8822E, or an 8822 without its revision.
        assert_eq!(member(&image, "8822-000e"), None);
        assert_eq!(member(&image, "8822-none"), None);
        for (other, chip) in chips.iter().enumerate() {
            if other != index {
                assert_eq!(member(&format!("rtl_bt/{}_fw.bin", chip.4), register), None);
            }
        }
        assert_eq!(member("rtl_bt/rtl8852cu_fw_v2.bin", register), None);
    }
}

/// The Intel controllers the driver takes by USB ID and had no file for:
/// the AX210 and BE200 (TLV), the 9260's two revisions, the 8265 and 8260.
#[test]
fn each_listed_intel_bluetooth_controller_has_its_files() {
    let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let tlv = format!("tlv-v1:sha256:{digest}");
    let rsa = |head: &str| {
        format!(
            "37:{head}:otp-00-00-00:key-00-00:locks-00-00-00:min-00-00-00:loader-01-1e-1a-00:unlock-00"
        )
    };
    for (driver, usb, revision, stem) in [
        (
            "intel-bluetooth-usb-tlv",
            "0032",
            tlv.clone(),
            "ibt-0041-0041",
        ),
        ("intel-bluetooth-usb-tlv", "0036", tlv, "ibt-0291-0291"),
        (
            "intel-bluetooth-usb-rsa",
            "0025",
            rsa("12:10:01:dev-0005"),
            "ibt-18-16-1",
        ),
        (
            "intel-bluetooth-usb-rsa",
            "0025",
            rsa("12:00:01:dev-0005"),
            "ibt-18-0-1",
        ),
        (
            "intel-bluetooth-usb-rsa",
            "0a2b",
            rsa("0c:10:00:dev-0010"),
            "ibt-12-16",
        ),
        (
            "intel-bluetooth-usb-rsa",
            "0a2b",
            rsa("0b:10:00:dev-0005"),
            "ibt-11-5",
        ),
    ] {
        for suffix in ["sfi", "ddc"] {
            let name = format!("intel/{stem}.{suffix}");
            let request = request(driver, &name, &format!("usb:8087:{usb}:0001"), &revision);
            assert_eq!(
                recipe(&request).map(|recipe| recipe.image.member),
                Some(name.as_str())
            );
        }
    }
    let wrong = request(
        "intel-bluetooth-usb-rsa",
        "intel/ibt-12-16.sfi",
        "usb:8087:0a2b:0001",
        &rsa("0c:10:00:dev-0011"),
    );
    assert!(recipe(&wrong).is_none());
}

/// An RTL8852CE combo's RTL_CHIP_SUBVER reads 0xbeef (TUF A16 FA608PP,
/// 0.6.2 boot log); btrtl ignores it unless it reads 0x8822, so the same
/// images bind as for a register reading 0x8852.
#[test]
fn rtl8852cu_bluetooth_binds_whatever_its_register_reads_but_8822() {
    let names = |requests: &[Request]| {
        select(requests)
            .unwrap()
            .selections()
            .iter()
            .map(|selection| {
                (
                    selection.request.name.clone(),
                    selection.recipe.image.member,
                )
            })
            .collect::<Vec<_>>()
    };
    let stock = rtl8852cu_requests(1, [0, 0]);
    let beef = rtl8852cu_requests_with(1, [0, 0], 0xbeef);
    assert!(beef[0].target.revision.contains(":register-beef-none:"));
    assert_eq!(names(&beef), names(&stock));
    for request in rtl8852cu_requests_with(1, [0, 0], 0x8822) {
        assert!(recipe(&request).is_none(), "{request:?}");
    }
}
