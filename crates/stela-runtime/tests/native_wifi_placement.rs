//! The native Wi-Fi path on the Mac mini M2's own DeviceTree
//! (`STELA_TEST_M2_DT_DIR/j473ap.adt`, 26B123): the root complex and port
//! that `stela_loader::devices::admit_native_wifi` presents must place
//! among the board's other devices, or the boot turns the path off.
#![cfg(feature = "std")]

use stela_loader::apple_device_tree::DeviceTree;
use stela_loader::devices::{
    NativeWifi, admit_native_wifi, admit_native_wifi_checked, board_accepts_placing, hide_agx,
    hide_unmodeled,
};
use stela_runtime::machine::mount;
use stela_soc_data::board;

/// The admission a bundle's preparation runs on the IPSW tree, after the
/// `/chosen` facts iBoot adds (as `stela-loader`'s own oracle tests do).
fn admitted(tree: &mut DeviceTree) -> Vec<String> {
    let chip: u32 = 0x8112;
    for (name, value) in [
        ("chip-id", chip.to_le_bytes().to_vec()),
        ("board-id", 0x24u32.to_le_bytes().to_vec()),
        ("dram-base", 0x8_0000_0000u64.to_le_bytes().to_vec()),
        ("dram-size", (16u64 << 30).to_le_bytes().to_vec()),
    ] {
        tree.set_property("/chosen", name, value).unwrap();
    }
    stela_loader::aic::publish(tree, chip).unwrap();
    stela_loader::nvram::publish(tree).unwrap();
    if let Some(controller) = stela_loader::lock_regs::table(chip, None) {
        stela_loader::lock_regs::publish(tree, controller).unwrap();
    }
    if let Some(controller) = stela_loader::lock_regs::ioa_table(chip, None) {
        stela_loader::lock_regs::publish_ioa(tree, controller).unwrap();
    }
    stela_loader::darts::publish(tree).unwrap();
    stela_loader::dvfs::publish(tree, chip).unwrap();
    let mut hidden = hide_unmodeled(tree);
    stela_loader::gpu_dvfs::publish(tree, chip).unwrap();
    hidden.extend(hide_agx(tree));
    hidden
}

fn j473() -> DeviceTree {
    let directory = std::env::var("STELA_TEST_M2_DT_DIR").unwrap();
    DeviceTree::parse(&std::fs::read(format!("{directory}/j473ap.adt")).unwrap()).unwrap()
}

/// The boot's check: the board, its PMGR admission and the root complex's
/// placement.
fn boot_accepts(tree: &DeviceTree, hidden: &[String]) -> Result<(), String> {
    board_accepts_placing(tree, hidden, |board| {
        mount::pcie_placement(board).map_err(|error| error.to_string())
    })
}

/// The tree without the Wi-Fi path places; the boot's check runs.
#[test]
#[ignore = "oracle: STELA_TEST_M2_DT_DIR"]
fn mac_mini_m2_places_without_its_own_wifi_hardware() {
    let mut tree = j473();
    let hidden = admitted(&mut tree);
    let parsed = board::board(&tree.serialize()).unwrap();
    assert!(parsed.pcie.is_none());
    boot_accepts(&tree, &hidden).unwrap();
}

/// Both Wi-Fi stages place on the real tree: the root complex's window at
/// 0x6_8c00_0000 owns what the PMGR's fabric bridge for the root complex
/// leaves, where test 5 stopped with "bridge placement: Overlap".
#[test]
#[ignore = "oracle: STELA_TEST_M2_DT_DIR"]
fn mac_mini_m2_places_its_own_wifi_hardware() {
    for stage in [NativeWifi::Chip, NativeWifi::Port] {
        let mut tree = j473();
        let mut hidden = admitted(&mut tree);
        let mut edited = tree.clone();
        let mut edited_hidden = hidden.clone();
        admit_native_wifi(&mut edited, stage, &mut edited_hidden).unwrap();
        boot_accepts(&edited, &edited_hidden).unwrap_or_else(|e| panic!("{stage:?}: {e}"));
        admit_native_wifi_checked(&mut tree, stage, &mut hidden, boot_accepts).unwrap();
        assert_eq!((tree, hidden), (edited, edited_hidden));
    }
}

/// A Wi-Fi tree whose root complex does not place (here its ECAM window
/// moved over its common block) turns the path off: the tree and
/// hidden-device ledger stay as `--no-wifi-native` has them.
#[test]
#[ignore = "oracle: STELA_TEST_M2_DT_DIR"]
fn mac_mini_m2_wifi_path_that_does_not_place_falls_back() {
    for stage in [NativeWifi::Chip, NativeWifi::Port] {
        let mut tree = j473();
        let mut hidden = admitted(&mut tree);
        let mut reg = tree.property("/arm-io/apcie", "reg").unwrap().value.clone();
        let common = reg[16..24].to_vec();
        reg[..8].copy_from_slice(&common);
        tree.set_property("/arm-io/apcie", "reg", reg).unwrap();
        let before = (tree.clone(), hidden.clone());
        let reason =
            admit_native_wifi_checked(&mut tree, stage, &mut hidden, boot_accepts).unwrap_err();
        assert!(
            reason.contains("PCIe window placement"),
            "{stage:?}: {reason}"
        );
        assert_eq!((tree.clone(), hidden.clone()), before);
        boot_accepts(&tree, &hidden).unwrap();
    }
}

/// The boot's whole mount (`mount::devices`) of the Wi-Fi tree up to its
/// memory controllers, which need the boot's own RAM owners, with stand-in
/// host inputs: an SSD of zeros, no cables, zero entropy and a USB-C HPM
/// image (`STELA_TEST_HPM_IMAGE`, any M2 board's) for each HPM. Test 5
/// stopped here with the root complex's window and the PMGR's fabric bridge
/// both claiming 0x6_8c00_0000.
#[test]
#[ignore = "oracle: STELA_TEST_HPM_IMAGE, STELA_TEST_M2_DT_DIR"]
fn mac_mini_m2_mounts_with_its_own_wifi_hardware() {
    use stela_soc::machine::{
        ConsoleBusy, ConsoleSink, Scanout, ScanoutFormat, ScanoutMode, UsbCables,
    };
    struct Discard;
    /// An SSD of zeros, as `stela-dev boot check` mounts, that drops writes.
    struct Sparse {
        identity: stela_drivers::block::Identity,
    }
    impl stela_drivers::block::BlockDevice for Sparse {
        fn identity(&self) -> &stela_drivers::block::Identity {
            &self.identity
        }
        fn read(
            &mut self,
            lba: u64,
            buffer: &mut [u8],
        ) -> Result<(), stela_drivers::block::BlockError> {
            self.identity.check(lba, buffer.len())?;
            buffer.fill(0);
            Ok(())
        }
        fn write(&mut self, lba: u64, data: &[u8]) -> Result<(), stela_drivers::block::BlockError> {
            self.identity.check_write(lba, data.len()).map(drop)
        }
    }
    impl ConsoleSink for Discard {
        fn transmit(&mut self, _: u8) -> Result<(), ConsoleBusy> {
            Ok(())
        }
    }
    impl Scanout for Discard {
        fn mode(&self) -> ScanoutMode {
            ScanoutMode {
                width: 1920,
                height: 1080,
                format: ScanoutFormat::Bgra8888,
            }
        }
        fn present(&mut self, _: &[u8]) -> Result<(), stela_contracts::Refusal> {
            Ok(())
        }
    }
    let hpm = std::fs::read(std::env::var("STELA_TEST_HPM_IMAGE").unwrap()).unwrap();
    let firmware = |name: &str| name.starts_with("USB-C_").then_some(hpm.as_slice());
    for stage in [NativeWifi::Chip, NativeWifi::Port] {
        let mut tree = j473();
        let mut hidden = admitted(&mut tree);
        admit_native_wifi_checked(&mut tree, stage, &mut hidden, boot_accepts).unwrap();
        let bytes = tree.serialize();
        let mut board = board::board(&bytes).unwrap();
        assert!(board.pcie.is_some(), "{stage:?}");
        if let Some(sep) = board.sep.as_mut() {
            sep.ecid.get_or_insert(0);
        }
        if let Some(states) = board.power_states.as_mut() {
            states.apply_admission(&bytes, &hidden).unwrap();
        }
        let mut log = String::new();
        let error = mount::devices(
            &board,
            Discard,
            mount::Inputs {
                programmed: mount::memory_locks(None, &Default::default()),
                reset: None,
                now: 0,
                wall: None,
                rtc_anchor: None,
                backing: Some(Box::new(Sparse {
                    identity: stela_drivers::block::Identity {
                        transport: stela_drivers::block::Transport::Nvme,
                        location: "check".into(),
                        model: "sparse".into(),
                        serial: "STELACHECK".into(),
                        blocks: 256 << 18,
                        block_size: 4096,
                        read_only: false,
                        features: Default::default(),
                    },
                })),
                sep_state: None,
                sep_observe: false,
                sep_recovery_policy_nonce: None,
                entropy: Box::new(|bytes: &mut [u8]| {
                    bytes.fill(0);
                    Ok(())
                }),
                restore: false,
                input: false,
                usb: UsbCables::default(),
                scanout: Some(Box::new(Discard)),
                firmware: &firmware,
                build: Some(stela_formats::builds::find("26B123").unwrap()),
            },
            &mut |arguments| log.push_str(&arguments.to_string()),
        )
        .err()
        .expect("the boot's memory owners are not stood in");
        // Every device the mount places before the memory controllers,
        // the root complex and the SoC's banks among them, placed; the
        // memory controllers need the boot's canonical RAM owners, which a
        // host test has none of.
        let error = error.to_string();
        assert!(
            error.contains("MCC/DCS/PTD mount requires"),
            "{stage:?}: {error}"
        );
        assert!(
            log.contains("DEVICES apcie config=0x690000000+0x10000000"),
            "{log}"
        );
    }
}
