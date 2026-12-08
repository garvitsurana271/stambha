//! Admission of the PCIe Wi-Fi path on a J473AP-shaped tree: the real nodes
//! with the properties admission reads (26B123 J473AP DeviceTree).
use super::super::hide_unmodeled;
use super::*;
use crate::apple_device_tree::Node;

fn node(name: &str, properties: &[(&str, &[u8])], children: Vec<Node>) -> Node {
    let mut node = Node::named(name).unwrap();
    for &(key, value) in properties {
        node.set_property(key, value.to_vec()).unwrap();
    }
    node.children = children;
    node
}

fn cells(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

const GPIO: u32 = 0x6a;
const APCIE_PHANDLE: u32 = 0x35;
const DART0: u32 = 0x42;
const MAPPER_WLAN: u32 = 0x43;
const MAPPER_BT: u32 = 0x44;
const DART1: u32 = 0x2e;

/// `/amfm`, `/arm-io/wlan`, `/arm-io/apcie` with ports 0 and 1, and the two
/// DARTs, as the 26B123 J473AP DeviceTree has them.
fn j473() -> DeviceTree {
    let reg: Vec<u8> = (0..26u64)
        .flat_map(|i| [0x6_8000_0000 + i * 0x1000, 0x1000])
        .flat_map(u64::to_le_bytes)
        .collect();
    let dart_functions = |dart: u32| {
        [
            (
                "function-dart_force_active",
                cells(&[dart, u32::from_be_bytes(*b"Fact")]),
            ),
            (
                "function-dart_request_sid",
                cells(&[dart, u32::from_be_bytes(*b"SReq")]),
            ),
            (
                "function-dart_release_sid",
                cells(&[dart, u32::from_be_bytes(*b"SRel")]),
            ),
            (
                "function-dart_self",
                cells(&[dart, u32::from_be_bytes(*b"Self")]),
            ),
        ]
    };
    let port = |index: u32, dart: u32, manual: bool, children: Vec<Node>| {
        let functions = dart_functions(dart);
        let mut properties: Vec<(&str, Vec<u8>)> = vec![
            ("compatible", b"apcie-bridge\0".to_vec()),
            ("apcie-port", cells(&[index])),
            (
                "function-perst",
                cells(&[GPIO, u32::from_be_bytes(*b"GPIO"), 0xa6, 0]),
            ),
            ("AAPL,phandle", cells(&[0x36 + index])),
        ];
        properties.extend(functions.iter().map(|(k, v)| (*k, v.clone())));
        if manual {
            properties.push(("manual-enable", Vec::new()));
            properties.push(("manual-enable-s2r", Vec::new()));
        }
        let borrowed: Vec<(&str, &[u8])> =
            properties.iter().map(|(k, v)| (*k, v.as_slice())).collect();
        node(&format!("pci-bridge{index}"), &borrowed, children)
    };
    let function = |name: &str, unit: &[u8], mapper: u32| {
        node(
            name,
            &[
                ("compatible", b"wlan-pcie,bcm4387\0wlan-pcie,bcm\0"),
                ("AAPL,unit-string", unit),
                ("iommu-parent", &cells(&[mapper])),
                ("device_type", b"pcie-device\0"),
            ],
            vec![],
        )
    };
    let mapper = |name: &str, phandle: u32| {
        node(
            name,
            &[
                ("compatible", b"iommu-mapper\0"),
                ("AAPL,phandle", &cells(&[phandle])),
                ("device_type", b"dart-mapper\0"),
            ],
            vec![],
        )
    };
    let dart = |name: &str, phandle: u32, children: Vec<Node>| {
        node(
            name,
            &[
                ("compatible", b"dart,t8110\0"),
                ("AAPL,phandle", &cells(&[phandle])),
                (
                    "reg",
                    &[
                        0x00, 0x80, 0x00, 0x81, 0x06, 0, 0, 0, 0, 0x40, 0, 0, 0, 0, 0, 0,
                    ],
                ),
                ("sid-count", &cells(&[3])),
                ("instance", &cells(&[0x4441_5254, 0, 0x5452_4144, 0])),
            ],
            children,
        )
    };
    let wlan = node(
        "wlan",
        &[
            ("device_type", b"wlan\0"),
            ("amfm-managed-port-control", b""),
            ("module-instance", b"miyake\0"),
            (
                "function-sac",
                &cells(&[0x104, u32::from_be_bytes(*b"SACC")]),
            ),
        ],
        vec![],
    );
    let amfm = node(
        "amfm",
        &[
            ("device_type", b"amfm\0"),
            (
                "function-pcie_port_control",
                &cells(&[APCIE_PHANDLE, u32::from_be_bytes(*b"PrtC"), 0x36]),
            ),
            (
                "function-reg_on",
                &cells(&[
                    0x91,
                    u32::from_be_bytes(*b"pKW4"),
                    u32::from_be_bytes(*b"gP0d"),
                    0x80_0000,
                ]),
            ),
        ],
        vec![],
    );
    let apcie = node(
        "apcie",
        &[
            ("compatible", b"apcie,t8112\0"),
            ("AAPL,phandle", &cells(&[APCIE_PHANDLE])),
            ("reg", &reg),
            ("#ports", &cells(&[4])),
        ],
        vec![
            port(
                0,
                DART0,
                true,
                vec![
                    function("wlan", b"00000000\0", MAPPER_WLAN),
                    function("bluetooth-pcie", b"00000001\0", MAPPER_BT),
                ],
            ),
            port(1, DART1, false, vec![]),
        ],
    );
    let gpio = node(
        "gpio",
        &[
            ("compatible", b"gpio,t8101\0"),
            ("AAPL,phandle", &cells(&[GPIO])),
        ],
        vec![],
    );
    DeviceTree {
        root: node(
            "",
            &[],
            vec![
                amfm,
                node(
                    "arm-io",
                    &[],
                    vec![
                        wlan,
                        apcie,
                        dart(
                            "dart-apcie0",
                            DART0,
                            vec![
                                mapper("mapper-apcie0-wlan", MAPPER_WLAN),
                                mapper("mapper-apcie0-bt", MAPPER_BT),
                            ],
                        ),
                        dart("dart-apcie1", DART1, vec![mapper("mapper-apcie1", 0x2f)]),
                        gpio,
                    ],
                ),
                node(
                    "sacm",
                    &[
                        ("compatible", b"sacm,1\0"),
                        ("AAPL,phandle", &cells(&[0x104])),
                    ],
                    vec![],
                ),
            ],
        ),
    }
}

fn compatible<'a>(tree: &'a DeviceTree, path: &str) -> Option<&'a [u8]> {
    tree.property(path, COMPATIBLE).map(|p| p.value.as_slice())
}

/// Without `--wifi-native` the boot never calls the admission, so the
/// prepared tree is what ordinary admission makes of it: the controller, its
/// DART and the Wi-Fi clients hidden, as before this path existed.
#[test]
fn without_the_option_admission_hides_the_whole_path_as_before() {
    let mut tree = j473();
    let hidden = hide_unmodeled(&mut tree);
    for path in [
        APCIE,
        PORT0,
        "/arm-io/apcie/pci-bridge0/wlan",
        "/arm-io/apcie/pci-bridge1",
        "/arm-io/dart-apcie0",
        "/arm-io/dart-apcie0/mapper-apcie0-wlan",
    ] {
        assert_eq!(compatible(&tree, path), None, "{path}");
    }
    assert!(tree.property(AMFM, IGNORE).is_some());
    assert!(tree.property(WLAN, IGNORE).is_some());
    assert!(tree.property(WLAN, "function-sac").is_some());
    assert!(tree.property(PORT0, "manual-enable").is_some());
    assert!(hidden.iter().any(|entry| entry == APCIE));
}

#[test]
fn the_port_stage_presents_port_0_alone_with_a_hidden_function() {
    let mut tree = j473();
    let mut hidden = hide_unmodeled(&mut tree);
    let notes = admit_native_wifi(&mut tree, NativeWifi::Port, &mut hidden).unwrap();
    assert_eq!(compatible(&tree, APCIE), Some(b"apcie,t8112\0".as_slice()));
    assert_eq!(compatible(&tree, PORT0), Some(b"apcie-bridge\0".as_slice()));
    assert!(tree.property(PORT0, "manual-enable").is_none());
    assert!(tree.property(PORT0, "manual-enable-s2r").is_none());
    assert!(tree.node("/arm-io/apcie/pci-bridge1").is_none());
    assert!(
        tree.node("/arm-io/apcie/pci-bridge0/bluetooth-pcie")
            .is_none()
    );
    assert_eq!(compatible(&tree, "/arm-io/apcie/pci-bridge0/wlan"), None);
    assert_eq!(
        compatible(&tree, "/arm-io/dart-apcie0"),
        Some(b"dart,t8110\0".as_slice())
    );
    assert_eq!(
        compatible(&tree, "/arm-io/dart-apcie0/mapper-apcie0-wlan"),
        Some(b"iommu-mapper\0".as_slice())
    );
    assert_eq!(
        compatible(&tree, "/arm-io/dart-apcie0/mapper-apcie0-bt"),
        None
    );
    assert_eq!(compatible(&tree, "/arm-io/dart-apcie1"), None);
    assert!(
        tree.property(AMFM, IGNORE).is_some(),
        "no Wi-Fi client binds"
    );
    assert!(tree.property(WLAN, IGNORE).is_some());
    assert!(tree.property(WLAN, "function-sac").is_some());
    assert!(notes.contains(&String::from("-/arm-io/apcie/pci-bridge1")));
    assert!(notes.contains(&format!("{PORT0} -manual-enable")));
    // The ledger keeps what stays hidden and loses what is visible or gone.
    assert!(
        !hidden
            .iter()
            .any(|entry| entry == APCIE || entry.starts_with("/arm-io/apcie/pci-bridge1"))
    );
    assert!(
        hidden
            .iter()
            .any(|entry| entry == "/arm-io/apcie/pci-bridge0/wlan")
    );
    assert!(hidden.iter().any(|entry| entry == AMFM));
}

/// The chip stage binds `AppleOLYHAL`, which enables port 0 itself through
/// its `PrtC` function, so the port keeps `manual-enable` and
/// `manual-enable-s2r` as on a Mac. Without them
/// (test 6) the controller trained the port at boot, every `PrtC` enable
/// was refused as already enabled, `AppleOLYHAL::start` failed, and its
/// second start, with the function already published, panicked on its
/// NULL port interface.
#[test]
fn the_chip_stage_leaves_port_0_for_its_wlan_clients_to_enable() {
    let mut tree = j473();
    let mut hidden = hide_unmodeled(&mut tree);
    let notes = admit_native_wifi(&mut tree, NativeWifi::Chip, &mut hidden).unwrap();
    assert!(tree.property(PORT0, "manual-enable").is_some());
    assert!(tree.property(PORT0, "manual-enable-s2r").is_some());
    assert!(
        !notes.iter().any(|note| note.contains("manual-enable")),
        "{notes:?}"
    );
    // The platform function its client calls.
    assert!(
        tree.property(WLAN, "function-pcie_port_control")
            .is_some_and(|p| p.value.get(..4) == Some(&APCIE_PHANDLE.to_le_bytes()[..]))
    );
    assert_eq!(compatible(&tree, APCIE), Some(b"apcie,t8112\0".as_slice()));
}

/// The chip stage has `AppleOLYHAL` power the chip and its port itself, by
/// `/amfm`'s own functions, and not through `AppleMultiFunctionManager`,
/// with which a Wi-Fi driver that cannot start ends in a panic after ten
/// power cycles instead of "leaving WiFi down". A tree whose `/amfm` lacks
/// either function keeps the path hidden.
#[test]
fn the_chip_stage_has_olyhal_power_the_chip_so_a_failed_start_is_no_panic() {
    let mut tree = j473();
    let mut hidden = hide_unmodeled(&mut tree);
    let admitted = (tree.clone(), hidden.clone());
    admit_native_wifi(&mut tree, NativeWifi::Chip, &mut hidden).unwrap();
    assert!(tree.property(WLAN, "amfm-managed-port-control").is_none());
    assert!(tree.property(AMFM, IGNORE).is_some(), "no second owner");
    assert!(hidden.iter().any(|entry| entry == AMFM));
    for name in ["function-reg_on", "function-pcie_port_control"] {
        let own = tree.property(AMFM, name).unwrap();
        assert_eq!(tree.property(WLAN, name).unwrap().value, own.value);
        let (mut tree, mut hidden) = admitted.clone();
        tree.node_mut(AMFM).unwrap().remove_property(name);
        let before = tree.clone();
        let error = admit_native_wifi(&mut tree, NativeWifi::Chip, &mut hidden).unwrap_err();
        assert_eq!(error, format!("/amfm has no {name}"));
        assert_eq!(tree, before);
    }
    assert!(tree.property(WLAN, "ignore-missing-endpoint").is_some());
}

/// An unmanaged port passes the driver's device wake to
/// `AppleEmbeddedPCIEPort::setDeviceWake`, which panics without
/// `function-device_wake` (test 6b): the chip stage gives port 0 one, on its
/// PERST#'s GPIO controller; the port stage, which no driver wakes, has none.
#[test]
fn the_chip_stage_gives_port_0_a_device_wake_so_the_drivers_is_no_panic() {
    let mut tree = j473();
    let mut hidden = hide_unmodeled(&mut tree);
    let admitted = (tree.clone(), hidden.clone());
    admit_native_wifi(&mut tree, NativeWifi::Chip, &mut hidden).unwrap();
    assert_eq!(
        tree.property(PORT0, "function-device_wake")
            .map(|p| p.value.clone()),
        Some(cells(&[GPIO, u32::from_be_bytes(*b"GPIO"), 0xa5, 0]))
    );
    let (mut tree, mut hidden) = admitted;
    admit_native_wifi(&mut tree, NativeWifi::Port, &mut hidden).unwrap();
    assert!(tree.property(PORT0, "function-device_wake").is_none());
}

#[test]
fn the_chip_stage_also_presents_the_function_and_its_platform_clients() {
    let mut tree = j473();
    let mut hidden = hide_unmodeled(&mut tree);
    admit_native_wifi(&mut tree, NativeWifi::Chip, &mut hidden).unwrap();
    assert_eq!(
        compatible(&tree, "/arm-io/apcie/pci-bridge0/wlan"),
        Some(b"wlan-pcie,bcm4387\0wlan-pcie,bcm\0".as_slice())
    );
    assert!(tree.property(WLAN, IGNORE).is_none());
    assert!(
        tree.property(WLAN, "function-sac").is_none(),
        "its provider is hidden"
    );
    assert_eq!(
        tree.property(WLAN, "module-instance")
            .map(|p| p.value.as_slice()),
        Some(b"hokkaido\0".as_slice()),
        "a platform macOS has BCM4387 firmware for"
    );
    assert!(
        !hidden
            .iter()
            .any(|entry| entry == WLAN || entry.ends_with("/wlan"))
    );
}

/// The driver's start fails without a usable address (boot 44): zeros, as
/// prepared trees have, or none, become a local one, a real one stays, and
/// the host station's replaces either.
#[test]
fn the_chip_stage_gives_the_wifi_interface_an_address_its_driver_takes() {
    const NAME: &str = "local-mac-address";
    let read = |tree: &DeviceTree| tree.property(WLAN, NAME).map(|p| p.value.clone());
    let own = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
    for (given, expected) in [
        (None, DEFAULT_ADDRESS),
        (Some([0; 6]), DEFAULT_ADDRESS),
        (Some([0xff; 6]), DEFAULT_ADDRESS),
        (Some(own), own),
    ] {
        let mut tree = j473();
        if let Some(given) = given {
            tree.set_property(WLAN, NAME, given.to_vec()).unwrap();
        }
        let mut hidden = hide_unmodeled(&mut tree);
        admit_native_wifi(&mut tree, NativeWifi::Chip, &mut hidden).unwrap();
        assert_eq!(read(&tree), Some(expected.to_vec()), "{given:?}");
        assert!(!set_wifi_address(&mut tree, [0; 6]));
        assert_eq!(read(&tree), Some(expected.to_vec()));
        let station = [0x74, 1, 2, 3, 4, 5];
        assert!(set_wifi_address(&mut tree, station));
        assert_eq!(
            read(&tree),
            Some(vec![0x76, 1, 2, 3, 4, 4]),
            "its own, or macOS takes the USB Ethernet adapter's saved name"
        );
    }
}

#[test]
fn a_tree_without_the_controller_is_left_unchanged() {
    let mut tree = j473();
    let mut hidden = hide_unmodeled(&mut tree);
    tree.root.children[1]
        .children
        .retain(|child| child.name() != Some("dart-apcie0"));
    let before = tree.clone();
    let ledger = hidden.clone();
    let error = admit_native_wifi(&mut tree, NativeWifi::Port, &mut hidden).unwrap_err();
    assert_eq!(hidden, ledger);
    assert!(error.contains("names DART 0x42"), "{error}");
    assert_eq!(tree, before);
}

/// Whether `tree` presents `dart-apcie0` to macOS.
fn presents_the_dart(tree: &DeviceTree) -> bool {
    compatible(tree, "/arm-io/dart-apcie0").is_some()
}

/// A path the boot's board refuses, where it took the tree as admitted,
/// leaves the tree and the ledger exactly as `--no-wifi-native` has them,
/// and says why, instead of stopping the boot (test 4: `dart-apcie0`'s
/// mappers refused at "Setting up the Mac's hardware").
#[test]
fn a_path_the_board_refuses_falls_back_to_the_tree_as_admitted() {
    for stage in [NativeWifi::Chip, NativeWifi::Port] {
        let mut tree = j473();
        let mut hidden = hide_unmodeled(&mut tree);
        let before = tree.clone();
        let ledger = hidden.clone();
        let refuses_the_dart = |tree: &DeviceTree, _: &[String]| match presents_the_dart(tree) {
            true => Err(String::from("dart-apcie0 mapper requires a SID word")),
            false => Ok(()),
        };
        let error =
            admit_native_wifi_checked(&mut tree, stage, &mut hidden, refuses_the_dart).unwrap_err();
        assert!(error.contains("requires a SID word"), "{error}");
        assert_eq!(tree, before, "{stage:?}");
        assert_eq!(hidden, ledger, "{stage:?}");
    }
}

/// A board that takes the path presents it as the unchecked admission does;
/// one that refuses the tree as admitted too leaves the refusal to the
/// boot, not to the Wi-Fi path, and the path stays.
#[test]
fn a_checked_path_stays_where_the_refusal_is_not_its_own() {
    let accepted = |_: &DeviceTree, _: &[String]| Ok(());
    let refused = |_: &DeviceTree, _: &[String]| Err(String::from("no CPUs"));
    for accepts in [
        &accepted as &dyn Fn(&DeviceTree, &[String]) -> core::result::Result<(), String>,
        &refused,
    ] {
        let mut tree = j473();
        let mut hidden = hide_unmodeled(&mut tree);
        let mut expected = tree.clone();
        let mut expected_hidden = hidden.clone();
        let notes =
            admit_native_wifi(&mut expected, NativeWifi::Chip, &mut expected_hidden).unwrap();
        assert_eq!(
            admit_native_wifi_checked(&mut tree, NativeWifi::Chip, &mut hidden, accepts).unwrap(),
            notes
        );
        assert!(presents_the_dart(&tree));
        assert_eq!(tree, expected);
        assert_eq!(hidden, expected_hidden);
    }
}
