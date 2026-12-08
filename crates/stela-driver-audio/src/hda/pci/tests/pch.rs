// SPDX-License-Identifier: GPL-2.0-only
//! pch behavior tests.
use super::*;
use crate::bus::pci::regs;

#[test]
fn hsw_bdw_snoop_preserves_status() {
    for device in [0x8c20, 0x8ca0, 0x8d20, 0x8d21, 0x9c20, 0x9c21, 0x9ca0] {
        for (version, kind) in [(1, 9), (2, 9), (1, 0), (2, 0)] {
            let (mut function, timer, bar) = pch_fixture(device, version, kind);
            let prepared = prepare_model(&mut function, &timer, bar).unwrap();
            assert_eq!(prepared.config().probe_policy, ProbePolicy::Once);
            assert_eq!(prepared.config().position_policy, PositionPolicy::Link);
            assert_eq!(prepared.config().dma_address_bits, 64);
            assert_eq!(function.config().words[30], 0xf91f_7255);
            assert_eq!(function.config().words[17], 0x5ac3_a5f0);
            assert_eq!(function.config().get16(0xb2) & (1 << 15), 0);
            let writes = &function.config().writes;
            assert!(
                writes
                    .iter()
                    .any(|(offset, width, value, time)| *offset == SCH_HDA_DEVC
                        && *width == 2
                        && *value == 0x7255
                        && *time >= 10_000)
            );
            assert!(
                !writes
                    .iter()
                    .any(|(offset, _, _, _)| matches!(*offset, 0x7a | ATI_SNOOP_CONTROL))
            );
            let written = writes.len();
            // Already coherent: the donor avoids rewriting Device Control.
            prepare_model(&mut function, &timer, bar).unwrap();
            assert!(
                !function.config().writes[written..]
                    .iter()
                    .any(|(offset, _, _, _)| *offset == SCH_HDA_DEVC)
            );
            assert_eq!(function.config().words[30], 0xf91f_7255);
        }
    }
}

#[test]
fn legacy_snoop_uses_global_tags() {
    for device in [
        0x1c20, 0x1d20, 0x1e20, 0x3b56, 0x3b57, 0x811b, 0x080a, 0x0f04, 0x2284,
    ] {
        let (mut function, timer, bar) = pch_fixture(device, 2, 9);
        let prepared = prepare_model(&mut function, &timer, bar).unwrap();
        assert_eq!(prepared.config().reset_policy, ResetPolicy::Generic);
        assert_eq!(prepared.config().stream_tag_policy, StreamTagPolicy::Global);
        assert_eq!(prepared.config().position_policy, PositionPolicy::Link);
        assert_eq!(function.config().words[30], 0xf91f_7255);
        assert_eq!(function.config().words[17], 0x5ac3_a5f0);
        assert!(
            !function
                .config()
                .writes
                .iter()
                .any(|(offset, _, _, _)| *offset == CGCTL)
        );
        assert!(timer.now_us() >= 10_000);
    }
}

#[test]
fn lewisburg_uses_separate_tags() {
    for &device in INTEL_LBG_IDS {
        let (mut function, timer, bar) = modern_pci_model_for(device);
        assert_eq!(
            prepare_model(&mut function, &timer, bar).unwrap_err(),
            AttachError::MappedPreflightRequired
        );
        assert!(function.config().writes.is_empty());
        // SAFETY: The local PCH function and byte-vector register model are the sole
        // platform owners and remain live through the adapter's borrow.
        let adapter = unsafe {
            prepare_with_registers(
                &mut function,
                bar,
                &timer,
                Ownership::ExclusiveLegacy,
                MappedModel::new(),
            )
        }
        .unwrap();
        assert_eq!(adapter.config().reset_policy, ResetPolicy::Generic);
        assert_eq!(
            adapter.config().stream_tag_policy,
            StreamTagPolicy::PerDirection
        );
        drop(adapter);
        assert_eq!(function.config().words[30], 0xf91f_7255);
        assert!(
            !function
                .config()
                .writes
                .iter()
                .any(|(offset, _, _, _)| *offset == CGCTL)
        );
    }
}

#[test]
fn malformed_snoop_capabilities_rejected() {
    for variant in 0..10 {
        let (mut function, timer, bar) = pch_fixture(0x8c20, 2, 9);
        match variant {
            0 => {
                // Unknown header directly aliases DEVC78.
                function.config().words[24] = 0x0001_7805;
                function.config().words[30] = 0xfe;
            }
            1 => {
                // PM74 body aliases DEVC; list contains no PCIe owner.
                function.config().words[24] = 0x0001_7405;
                function.config().words[29] = 0x0003_0001;
            }
            2 => {
                // MSI-X70 body aliases the owned field.
                function.config().words[28] = 0x8000_0011;
            }
            3 => {
                // A PCIe cap74 makes78 Device Capability, not Control.
                function.config().words[24] = 0x0001_7405;
                function.config().words[29] = 0x0092_0010;
            }
            4 => {
                // Unknown PCIe version.
                function.config().words[28] = 0x0090_b010;
            }
            5 => {
                // Root event collector lacks endpoint Device Control.
                function.config().words[28] = 0x00a2_b010;
            }
            6 => {
                // A second header in the owned PCIe body.
                function.config().words[28] = 0x0092_8010;
                function.config().words[32] = 0xfe;
            }
            7 => {
                // A reverse alias: earlier MSI body contains PCIe header.
                function.config().words[24] = 0x0101_6c05;
                function.config().words[27] = 0x0092_0010;
            }
            8 => {
                // Failed PCIe flags read cannot select a layout.
                function.config().words[28] = 0xffff_b010;
            }
            _ => {
                // Unknown body70 may cover 78, and no PCIe capability owns it.
                function.config().words[28] = 0xb0fe;
            }
        }
        let refused = prepare_model(&mut function, &timer, bar).unwrap_err();
        assert_eq!(
            refused,
            match variant {
                6 => AttachError::PciCapability(crate::bus::pci::CapabilityError::Overlap {
                    offset: 0x80
                }),
                7 => AttachError::PciCapability(crate::bus::pci::CapabilityError::Overlap {
                    offset: 0x6c
                }),
                8 => AttachError::PciCapability(crate::bus::pci::CapabilityError::FailedRead {
                    offset: 0x72
                }),
                0 => AttachError::InvalidCapabilities(CapabilityRefusal::ControlOverlap {
                    control: 0x78,
                    offset: 0x78,
                    id: 0xfe,
                }),
                1 => AttachError::InvalidCapabilities(CapabilityRefusal::ControlOverlap {
                    control: 0x78,
                    offset: 0x74,
                    id: 1,
                }),
                2 => AttachError::InvalidCapabilities(CapabilityRefusal::ControlOverlap {
                    control: 0x78,
                    offset: 0x70,
                    id: 0x11,
                }),
                3 | 5 => AttachError::InvalidCapabilities(CapabilityRefusal::ControlOverlap {
                    control: 0x78,
                    offset: if variant == 3 { 0x74 } else { 0x70 },
                    id: 0x10,
                }),
                4 =>
                    AttachError::InvalidCapabilities(CapabilityRefusal::PcieLayout { offset: 0x70 }),
                _ => AttachError::InvalidCapabilities(CapabilityRefusal::UnsizedBeforeControl {
                    control: 0x78,
                    offset: 0x70,
                    id: 0xfe,
                }),
            }
        );
        assert!(function.config().writes.is_empty(), "variant {variant}");
    }
}

/// Linux azx_init_pci (sound/hda/controllers/intel.c) reads the word at
/// INTEL_SCH_HDA_DEVC (0x78) and clears No Snoop (bit 11) when it is set, on
/// every AZX_SNOOP_TYPE_SCH identity, with no capability check: Intel's
/// 00:1f.3 HD Audio lists only PM and MSI (tester log 8086:a3f0:
/// `PcieOwnerMissing { found: None }`).
fn without_pcie(function: &mut Function<Model>) {
    // PM50 -> MSI60, which ends the list: no PCIe capability at 70.
    function.config().words[24] = 0x0001_0005;
    function.config().words[28] = 0;
    function.config().words[29] = 0;
}

fn snoop_cleared_like_linux(function: &mut Function<Model>) {
    let config = function.config();
    // No Snoop (bit 11) cleared, Device Status W1C byte at 7a untouched.
    assert_eq!(config.words[30], 0xf91f_7255);
    assert!(
        config
            .writes
            .iter()
            .any(|(offset, width, value, _)| *offset == SCH_HDA_DEVC
                && *width == 2
                && *value == 0x7255)
    );
    assert!(
        !config
            .writes
            .iter()
            .any(|(offset, _, _, _)| *offset == 0x7a)
    );
}

#[test]
fn snoop_without_pcie_capability_matches_linux() {
    for device in [0x8c20, 0x9ca0, 0x1c20, 0x2284] {
        let (mut function, timer, bar) = pch_fixture(device, 2, 9);
        without_pcie(&mut function);
        prepare_model(&mut function, &timer, bar).unwrap();
        snoop_cleared_like_linux(&mut function);
    }
}

#[test]
fn modern_snoop_without_pcie_capability_matches_linux() {
    // Comet Lake-S (diamond), then other 00:1f.3 PCH identities.
    for device in [0xa3f0, 0xa170, 0xa2f0, 0x06c8, 0x43c8, 0x7a50] {
        let (mut function, timer, bar) = modern_pci_model_for(device);
        without_pcie(&mut function);
        // SAFETY: The PCI function and mapped byte vector are owned by this test; Rc
        // aliases are used sequentially. No firmware or background DMA can race them.
        let adapter = unsafe {
            prepare_with_registers(
                &mut function,
                bar,
                &timer,
                Ownership::ExclusiveLegacy,
                MappedModel::new(),
            )
        }
        .unwrap();
        assert_eq!(adapter.config().reset_policy, ResetPolicy::IntelClockGate);
        drop(adapter);
        snoop_cleared_like_linux(&mut function);
    }
}

#[test]
fn snoop_without_capability_list_matches_linux() {
    let (mut function, timer, bar) = pch_fixture(0x8c20, 2, 9);
    function.config().words[1] &= !(u32::from(regs::STATUS_CAP_LIST) << 16);
    prepare_model(&mut function, &timer, bar).unwrap();
    snoop_cleared_like_linux(&mut function);
}

#[test]
fn coherent_snoop_without_pcie_capability_is_not_rewritten() {
    // Linux writes 0x78 only when No Snoop is set.
    let (mut function, timer, bar) = pch_fixture(0x8c20, 2, 9);
    without_pcie(&mut function);
    function.config().words[30] = 0xf91f_7255;
    prepare_model(&mut function, &timer, bar).unwrap();
    assert!(
        !function
            .config()
            .writes
            .iter()
            .any(|(offset, _, _, _)| *offset == SCH_HDA_DEVC)
    );
}

#[test]
fn snoop_without_pcie_still_refuses_bodies_over_it() {
    // MSI with 64-bit and mask bits at 0x64 ends at 0x7c: its body covers 78.
    let (mut function, timer, bar) = pch_fixture(0x8c20, 2, 9);
    function.config().words[20] = 0x0003_6401; // PM50 -> MSI64.
    function.config().words[25] = 0x0181_0005;
    function.config().words[28] = 0;
    function.config().words[29] = 0;
    assert_eq!(
        prepare_model(&mut function, &timer, bar).unwrap_err(),
        AttachError::InvalidCapabilities(CapabilityRefusal::ControlOverlap {
            control: 0x78,
            offset: 0x64,
            id: 5,
        })
    );
    assert!(function.config().writes.is_empty());
}

#[test]
fn snoop_failure_stops_at_the_failed_control() {
    // A word that keeps No Snoop is kept, not refused (below).
    for variant in [0, 2] {
        let (mut function, timer, bar) = pch_fixture(0x9ca0, 2, 9);
        match variant {
            0 => function.config().set16(SCH_HDA_DEVC, u16::MAX),
            _ => function.config().failed_snoop_read = true,
        }
        assert_eq!(
            prepare_model(&mut function, &timer, bar).unwrap_err(),
            match variant {
                0 => Rejection::read(Site::ControlUnreadable, SCH_HDA_DEVC, u16::MAX),
                // DEVC 0x7a55 with No Snoop clear is 0x7255.
                _ => Rejection::wrote(Site::ControlNotAccepted, SCH_HDA_DEVC, 0x7255u16, u16::MAX),
            }
        );
        let config = function.config();
        assert_eq!(
            config.get16(regs::COMMAND) & (regs::COMMAND_MASTER | regs::COMMAND_MEMORY),
            0
        );
        if variant == 0 {
            assert!(
                !config
                    .writes
                    .iter()
                    .any(|(offset, _, _, _)| *offset == SCH_HDA_DEVC)
            );
        } else {
            let failed_access = config
                .writes
                .iter()
                .rposition(|(offset, _, _, _)| *offset == SCH_HDA_DEVC)
                .unwrap();
            assert_eq!(
                failed_access + 1,
                config.writes.len(),
                "effects continued after failed snoop acknowledgement"
            );
        }
        assert!(
            !config
                .writes
                .iter()
                .any(|(offset, _, value, _)| *offset == regs::COMMAND
                    && *value & u32::from(regs::COMMAND_MASTER) != 0)
        );
        assert_eq!(config.words[30] >> 16, 0xf91f);
    }
}

#[test]
fn dsp_and_unknown_profiles_rejected() {
    for (class, stale_enumeration) in [
        ([4, 1, 0], false),
        ([4, 3, 0x80], false),
        ([4, 1, 0], true),
        ([4, 3, 0x80], true),
    ] {
        let (mut function, timer, bar) = pch_fixture(0x8c20, 2, 9);
        if !stale_enumeration {
            function.class = class;
        }
        function.config().words[2] =
            (u32::from(class[0]) << 24) | (u32::from(class[1]) << 16) | (u32::from(class[2]) << 8);
        assert_eq!(
            prepare_model(&mut function, &timer, bar).unwrap_err(),
            AttachError::UnsupportedController
        );
        assert!(function.config().writes.is_empty());
    }
    for device in [0x0a0c, 0x160c, 0xa828, 0xe428, 0xe328, 0xd328, 0x5a98] {
        assert_eq!(
            identity(INTEL, device, CLASS),
            Err(AttachError::UnsupportedController)
        );
    }
}

/// Linux reads the SCH snoop word back only to print it: a DEVC that keeps
/// No Snoop is kept for the log and the function prepared.
#[test]
fn snoop_word_that_keeps_no_snoop_is_kept_as_linux_does() {
    let (mut function, timer, bar) = pch_fixture(0x9ca0, 2, 9);
    function.config().reject_snoop = true;
    let prepared = prepare_model(&mut function, &timer, bar).unwrap();
    assert_eq!(
        prepared
            .control_readbacks()
            .iter()
            .copied()
            .collect::<alloc::vec::Vec<_>>(),
        [ControlReadback {
            offset: SCH_HDA_DEVC,
            wrote: 0x7255,
            read: 0x7a55,
        }]
    );
    assert_ne!(
        function.config().get16(regs::COMMAND) & regs::COMMAND_MASTER,
        0
    );
}
