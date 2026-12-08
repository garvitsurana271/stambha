//! The PCIe Wi-Fi path a boot presents with `--wifi-native-port` or
//! `--wifi-native`: J473AP's real root complex and its port 0, admitted
//! after ordinary admission hid them, since the machine models them
//! (`stela_soc::apcie`) only for such a boot. Without either option the
//! tree is left exactly as admission made it.
//!
//! What macOS 27.2 (26B123) needs and why:
//! - `/arm-io/apcie` gets `apcie,t8112` back, which `AppleT8112PCIe` binds,
//!   and `pci-bridge0` its `apcie-bridge`, which `ApplePCIEHostBridge` binds
//!   on the root port.
//! - With `--wifi-native-port` port 0 loses `manual-enable` and
//!   `manual-enable-s2r`. `AppleEmbeddedPCIEPort::initWithAPCIeAndRegistryEntry`
//!   reads them (0xfffffe000944e420..0x944e488) and
//!   `AppleEmbeddedPCIE::configure` enables at boot only the ports
//!   `autoEnable` (0x...9456214) accepts, then waits for their links
//!   (`_waitForLinkUp`, 0x...944337c). A manual-enable port waits for a
//!   client's `PrtC` platform function, which on J473AP only
//!   `AppleMultiFunctionManager` calls for the WLAN, and that stage binds
//!   no WLAN client: without the property the controller trains port 0
//!   itself.
//! - With `--wifi-native` port 0 keeps both, as on a Mac: `AppleOLYHAL`
//!   binds, and the port is its to enable, in `start`, through `PrtC`. A
//!   port the controller already trained refuses the call:
//!   `AppleEmbeddedPCIEPort::enableGated` (0x...9465128) answers "trying to
//!   enable the port that is already enabled" with kIOReturnAborted. So
//!   `AppleOLYHAL::start` failed ("BCMWLAN Device did Not Enumerate") and
//!   stopped, and when the provider was matched again after the userspace
//!   reboot (`deferred rematching`), a second `start` found the function's
//!   `IOPCIDevice` already published: the publish notifier `start` installs
//!   before it creates its PCIe port interface (`addMatchingNotification`
//!   at 0x...9b147c8, `createPortInterfacePCIe` at 0x...9b14b94) ran at
//!   once and its handler (`serviceNotifier` block, 0x...9b1a5ac) read the
//!   interface, still NULL, and panicked with a data abort at address 0
//!   (test 6, boots 39 and 40). On a Mac the function only appears once
//!   `AppleOLYHAL` has turned the port on, after the interface exists.
//! - The other root ports go: J473AP's port 1 (an ASM3142 xHCI) and port 2
//!   (Ethernet) have no model, and each names its own DART
//!   (`function-dart_*`) that admission hid; `initWithAPCIeAndRegistryEntry`
//!   requires those functions (0x...9f9f76c..0x...9f9f81c).
//! - Port 0's second function, `bluetooth-pcie`, goes: the guest's
//!   Bluetooth stays on USB (`stela_soc::usb::hci`).
//! - `dart-apcie0` and the mapper the Wi-Fi function's `iommu-parent`
//!   names get `dart,t8110` and `iommu-mapper` back, so port 0's
//!   `function-dart_*` reach a DART and the function's DMA a stream.
//! - With `--wifi-native-port` the Wi-Fi child stays hidden and the port
//!   presents a neutral function no driver claims. With `--wifi-native` the
//!   child keeps `wlan-pcie,bcm4387`, and `/arm-io/wlan` loses
//!   `AAPL,ignore` so that `AppleBCMWLANBusInterfacePCIe` and `AppleOLYHAL`
//!   bind as on a Mac.
//! - With `--wifi-native` `AppleOLYHAL` powers the chip and its port
//!   itself, not through `AppleMultiFunctionManager`: `/amfm` stays hidden,
//!   `/arm-io/wlan` loses `amfm-managed-port-control`, by which both
//!   `withProvider`s (mac14g kernelcache 0xfffffe0009b550f0,
//!   0x...9b5fe60) choose, and gets `/amfm`'s `function-reg_on` and
//!   `function-pcie_port_control`. A managed port panics macOS when the
//!   Wi-Fi driver cannot start: `requestDextInitFailureChipReset`
//!   (0x...9b5b9ec) power cycles the chip for each failed start that asks
//!   for it and panics at the eleventh, and a link kept down to stop it
//!   panics `AppleMultiFunctionManager`. An unmanaged port logs "leaving
//!   WiFi down" (0x...9b5bc44) and macOS goes on, on the USB Ethernet
//!   bridge. `ignore-missing-endpoint` rules out `start`'s own panic for a
//!   port that does not train (0x...9b57c24). The driver asserts device
//!   wake before its firmware says it needs none (`deferredStart`,
//!   0x...8f3b698); the managed interface ignores the call, the unmanaged
//!   one passes it to the port, which panics without `function-device_wake`
//!   (`AppleEmbeddedPCIEPort::setDeviceWake`, 0x...9463fa8; test 6b). No M2
//!   Mac has one, so port 0 gets one, beside its `function-perst` on the
//!   same GPIO controller, on a pin nothing uses. No M2 Mac's tree has its
//!   WLAN unmanaged. [Inference: the DriverKit driver takes both modes, as
//!   the kernelcache's build of it does; the hardware boot settles it.]
use super::{COMPATIBLE, IGNORE, PHANDLE};
use crate::apple_device_tree::{DeviceTree, Node};
use alloc::{format, string::String, vec::Vec};
use stela_soc_data::board;

const APCIE: &str = "/arm-io/apcie";
const PORT0: &str = "/arm-io/apcie/pci-bridge0";
/// Port 0's device wake function, and the GPIO pin it drives, which nothing
/// in J473AP's tree uses.
const DEVICE_WAKE: &str = "function-device_wake";
const DEVICE_WAKE_PIN: u32 = 0xa5;
const FUNCTION: &str = "wlan";
const AMFM: &str = "/amfm";
const SAC: &str = "function-sac";
/// Has `AppleOLYHAL` leave the chip's power and port to
/// `AppleMultiFunctionManager`.
const MANAGED: &str = "amfm-managed-port-control";
/// The platform functions `AppleOLYHAL` powers the chip and enables its
/// port by when they are its own, as `/amfm` has them.
const POWER: [&str; 2] = ["function-reg_on", "function-pcie_port_control"];
const MISSING_ENDPOINT: &str = "ignore-missing-endpoint";
/// The Wi-Fi module's platform, which macOS finds the firmware by, and the
/// M2 MacBook Air's, whose BCM4387 module the chip's OTP names
/// (`stela_soc::bcm4387::otp`); the Mac mini M2's own `miyake` has firmware
/// for the BCM4388 alone.
const MODULE: &str = "module-instance";
const PLATFORM: &str = "hokkaido";
const WLAN: &str = "/arm-io/wlan";
/// The Wi-Fi address. `AppleBCMWLANProvisioningManager::validateData` fails
/// the driver's start without one ("AppleBCMWLANCore::start failed at line
/// 2497", boot 44): it must be 6 bytes, not zero and not multicast
/// (`gatherMacAddress`), where the prepared tree has six zeros.
const ADDRESS: &str = "local-mac-address";
/// The address until the boot gives the host station's
/// ([`set_wifi_address`]): locally administered, as `stela_soc`'s chip has.
const DEFAULT_ADDRESS: [u8; 6] = [0x02, 0x53, 0x54, 0x4d, 0x42, 0x01];
const MANUAL: [&str; 3] = [
    "manual-enable",
    "manual-enable-s2r",
    "manual-enable-defer-scan",
];

/// How much of the PCIe Wi-Fi path a boot presents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeWifi {
    /// The root complex and port 0 with a neutral function (M0).
    Port,
    /// The root complex, port 0 and the BCM4387 function, with the
    /// platform nodes its drivers bind (M1 onward).
    Chip,
}

/// Admit the PCIe Wi-Fi path `stage` names into an admitted tree, returning
/// one ledger line per change. The admission ledger `hidden` loses the
/// entries of what is visible again and of the nodes that went, so the
/// PMGR's admission evidence (`PowerStates::apply_admission`) matches the
/// tree. A tree that lacks any piece is left unchanged, as is `hidden`, and
/// the reason returned.
pub fn admit_native_wifi(
    tree: &mut DeviceTree,
    stage: NativeWifi,
    hidden: &mut Vec<String>,
) -> core::result::Result<Vec<String>, String> {
    let mut edited = tree.clone();
    let notes = admit(&mut edited, stage)?;
    *tree = edited;
    let admitted: Vec<&str> = notes
        .iter()
        .filter(|note| note.contains(" +compatible") || note.ends_with(IGNORE))
        .filter_map(|note| note.split_once(' ').map(|(path, _)| path))
        .collect();
    hidden.retain(|entry| match entry.split_once(' ') {
        Some((path, _)) => tree.node(path).is_some(),
        None => tree.node(entry).is_some() && !admitted.contains(&entry.as_str()),
    });
    Ok(notes)
}

/// As [`admit_native_wifi`], then the boot's own check of the tree
/// (`accepts`, [`board_accepts`] on a boot) must pass on the result. A
/// result it refuses, where it passed the tree as admitted, leaves the tree
/// and `hidden` as they were, as `--no-wifi-native` would, and returns the
/// reason: macOS's own Wi-Fi hardware never stops a boot. A refusal the
/// admitted tree shares is not the Wi-Fi path's, and the path stays.
pub fn admit_native_wifi_checked(
    tree: &mut DeviceTree,
    stage: NativeWifi,
    hidden: &mut Vec<String>,
    accepts: impl Fn(&DeviceTree, &[String]) -> core::result::Result<(), String>,
) -> core::result::Result<Vec<String>, String> {
    let mut edited = tree.clone();
    let mut edited_hidden = hidden.clone();
    let notes = admit_native_wifi(&mut edited, stage, &mut edited_hidden)?;
    if let Err(reason) = accepts(&edited, &edited_hidden)
        && accepts(tree, hidden).is_ok()
    {
        return Err(format!("the Mac's hardware refuses it ({reason})"));
    }
    *tree = edited;
    *hidden = edited_hidden;
    Ok(notes)
}

/// Whether the board the boot builds from `tree` accepts it: the board
/// parses, and its PMGR's admission evidence agrees with `hidden`, as
/// "Setting up the Mac's hardware" requires.
pub fn board_accepts(tree: &DeviceTree, hidden: &[String]) -> core::result::Result<(), String> {
    board_accepts_placing(tree, hidden, |_| Ok(()))
}

/// As [`board_accepts`], then `place` must accept the admitted board: a
/// boot passes its devices' placement, which the board's parse alone does
/// not check (a root-complex window a PMGR bank also claims).
pub fn board_accepts_placing(
    tree: &DeviceTree,
    hidden: &[String],
    place: impl FnOnce(&board::Board) -> core::result::Result<(), String>,
) -> core::result::Result<(), String> {
    let bytes = tree.serialize();
    let mut board = board::board(&bytes).map_err(|error| format!("{error}"))?;
    if let Some(states) = board.power_states.as_mut() {
        states
            .apply_admission(&bytes, hidden)
            .map_err(|error| format!("{error}"))?;
    }
    place(&board)
}

fn admit(tree: &mut DeviceTree, stage: NativeWifi) -> core::result::Result<Vec<String>, String> {
    let mut notes = Vec::new();
    let apcie = tree
        .node_mut(APCIE)
        .ok_or_else(|| format!("{APCIE} is not in the tree"))?;
    if apcie
        .property("reg")
        .is_none_or(|reg| reg.value.len() < 11 * 16)
    {
        return Err(format!("{APCIE} has no port 0 registers"));
    }
    set_compatible(apcie, APCIE, b"apcie,t8112\0", &mut notes)?;
    let removed: Vec<String> = apcie
        .children
        .iter()
        .filter_map(|child| child.name())
        .filter(|name| *name != "pci-bridge0")
        .map(String::from)
        .collect();
    apcie
        .children
        .retain(|child| child.name() == Some("pci-bridge0"));
    for name in removed {
        notes.push(format!("-{APCIE}/{name}"));
    }
    let port = tree
        .node_mut(PORT0)
        .ok_or_else(|| format!("{PORT0} is not in the tree"))?;
    if port.property("apcie-port").and_then(|p| p.as_u32()) != Some(0) {
        return Err(format!("{PORT0} is not apcie-port 0"));
    }
    set_compatible(port, PORT0, b"apcie-bridge\0", &mut notes)?;
    // Only the port stage, which binds no WLAN client to enable the port,
    // has the controller train it at boot; the chip stage leaves it to
    // `AppleOLYHAL` (module documentation).
    if stage == NativeWifi::Port {
        for name in MANUAL {
            if port.remove_property(name).is_some() {
                notes.push(format!("{PORT0} -{name}"));
            }
        }
    } else {
        let mut wake = port
            .property("function-perst")
            .map(|p| p.value.clone())
            .filter(|value| value.len() == 16 && value[4..8] == *b"OIPG")
            .ok_or_else(|| format!("{PORT0} has no PERST# on a GPIO"))?;
        wake[8..12].copy_from_slice(&DEVICE_WAKE_PIN.to_le_bytes());
        wake[12..].fill(0);
        port.set_property(DEVICE_WAKE, wake)
            .map_err(|error| format!("{PORT0}: {error:?}"))?;
        notes.push(format!("{PORT0} +{DEVICE_WAKE} pin {DEVICE_WAKE_PIN:#x}"));
    }
    let dart = port
        .property("function-dart_self")
        .and_then(|p| p.value.get(..4))
        .map(|cell| u32::from_le_bytes(cell.try_into().expect("4 bytes")))
        .ok_or_else(|| format!("{PORT0} names no DART"))?;
    let removed: Vec<String> = port
        .children
        .iter()
        .filter_map(|child| child.name())
        .filter(|name| *name != FUNCTION)
        .map(String::from)
        .collect();
    port.children.retain(|child| child.name() == Some(FUNCTION));
    for name in removed {
        notes.push(format!("-{PORT0}/{name}"));
    }
    let function = port
        .child_mut(FUNCTION)
        .ok_or_else(|| format!("{PORT0} has no {FUNCTION} function"))?;
    let mapper = function
        .property("iommu-parent")
        .and_then(|p| p.as_u32())
        .ok_or_else(|| format!("{PORT0}/{FUNCTION} has no iommu-parent"))?;
    let path = format!("{PORT0}/{FUNCTION}");
    match stage {
        NativeWifi::Port => {
            if function.remove_property(COMPATIBLE).is_some() {
                notes.push(format!("{path} -compatible"));
            }
        }
        NativeWifi::Chip => set_compatible(
            function,
            &path,
            b"wlan-pcie,bcm4387\0wlan-pcie,bcm\0",
            &mut notes,
        )?,
    }
    let dart_path = path_of(&tree.root, "", dart)
        .ok_or_else(|| format!("{PORT0} names DART {dart:#x}, which is not in the tree"))?;
    let dart_node = tree.node_mut(&dart_path).expect("found path");
    set_compatible(dart_node, &dart_path, b"dart,t8110\0", &mut notes)?;
    let mapper_name = dart_node
        .children
        .iter()
        .find(|child| child.property(PHANDLE).and_then(|p| p.as_u32()) == Some(mapper))
        .and_then(|child| child.name())
        .map(String::from)
        .ok_or_else(|| format!("{path} iommu-parent {mapper:#x} is not a mapper of {dart_path}"))?;
    let mapper_node = dart_node.child_mut(&mapper_name).expect("found child");
    set_compatible(
        mapper_node,
        &format!("{dart_path}/{mapper_name}"),
        b"iommu-mapper\0",
        &mut notes,
    )?;
    if stage == NativeWifi::Chip {
        let mut power = Vec::new();
        for name in POWER {
            let function = tree
                .property(AMFM, name)
                .ok_or_else(|| format!("{AMFM} has no {name}"))?;
            power.push((name, function.value.clone()));
        }
        let wlan = tree
            .node_mut(WLAN)
            .ok_or_else(|| format!("{WLAN} is not in the tree"))?;
        if wlan.remove_property(IGNORE).is_some() {
            notes.push(format!("{WLAN} -{IGNORE}"));
        }
        if wlan.remove_property(MANAGED).is_some() {
            notes.push(format!("{WLAN} -{MANAGED}"));
        }
        power.push((MISSING_ENDPOINT, Vec::new()));
        for (name, value) in power {
            wlan.set_property(name, value)
                .map_err(|error| format!("{WLAN}: {error:?}"))?;
            notes.push(format!("{WLAN} +{name}"));
        }
        wlan.set_property(MODULE, format!("{PLATFORM}\0").into_bytes())
            .map_err(|error| format!("{WLAN}: {error:?}"))?;
        notes.push(format!("{WLAN} {MODULE} {PLATFORM}"));
        if !tree
            .property(WLAN, ADDRESS)
            .is_some_and(|p| usable_address(&p.value))
        {
            set_address(tree, DEFAULT_ADDRESS)?;
            notes.push(format!("{WLAN} {ADDRESS}"));
        }
        // J473AP's `/arm-io/wlan` names `/sacm` (`sacm,1`) in its
        // `function-sac`; nothing models that block, so a platform function
        // looked up there would wait for a provider that never starts. The
        // function goes while its provider is hidden. [Inference: the
        // WLAN drivers treat a missing `function-sac` as no SAC; the
        // hardware boot settles it.]
        let sac = tree
            .property(WLAN, SAC)
            .and_then(|p| p.value.get(..4))
            .map(|cell| u32::from_le_bytes(cell.try_into().expect("4 bytes")));
        if let Some(provider) = sac
            && path_of(&tree.root, "", provider)
                .is_none_or(|path| tree.property(&path, COMPATIBLE).is_none())
        {
            tree.node_mut(WLAN)
                .expect("checked above")
                .remove_property(SAC);
            notes.push(format!("{WLAN} -{SAC}"));
        }
    }
    Ok(notes)
}

/// Whether macOS's Wi-Fi driver takes `address` as the interface's.
fn usable_address(address: &[u8]) -> bool {
    address.len() == 6 && address[0] & 1 == 0 && address.iter().any(|&byte| byte != 0)
}

fn set_address(tree: &mut DeviceTree, address: [u8; 6]) -> core::result::Result<(), String> {
    tree.set_property(WLAN, ADDRESS, address.to_vec())
        .map_err(|error| format!("{WLAN}: {error:?}"))
}

/// Give macOS's Wi-Fi interface an address made from the host `station`'s,
/// in a tree [`admit_native_wifi`] gave the chip. Returns whether it did: a
/// station address the driver would refuse leaves the tree's own.
///
/// It is never the station's own, which the USB Ethernet adapter has: macOS
/// names an interface as it saved it for its address, so a Wi-Fi interface
/// with the adapter's asked for the adapter's en2 and never attached
/// ("interface name en2 is unavailable", boot 46). It is locally
/// administered and the same on every boot; the bridge to the station
/// translates it (`stela_soc::bcm4387::bridge`).
pub fn set_wifi_address(tree: &mut DeviceTree, station: [u8; 6]) -> bool {
    let mut address = station;
    address[0] |= 2;
    address[5] ^= 1;
    usable_address(&station) && set_address(tree, address).is_ok()
}

/// Give `node` `compatible` `value`, noting it when it changes.
fn set_compatible(
    node: &mut Node,
    path: &str,
    value: &[u8],
    notes: &mut Vec<String>,
) -> core::result::Result<(), String> {
    if node.property(COMPATIBLE).is_some_and(|p| p.value == value) {
        return Ok(());
    }
    node.set_property(COMPATIBLE, value.to_vec())
        .map_err(|error| format!("{path}: {error:?}"))?;
    let shown =
        core::str::from_utf8(value.split(|&b| b == 0).next().unwrap_or_default()).unwrap_or("?");
    notes.push(format!("{path} +compatible {shown}"));
    Ok(())
}

/// The path of the node whose phandle is `phandle`.
fn path_of(node: &Node, path: &str, phandle: u32) -> Option<String> {
    super::path_of(node, path, phandle)
}

#[cfg(test)]
mod tests;
