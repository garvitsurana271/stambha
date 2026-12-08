//! The T8112 PCIe root complex (`/arm-io/apcie`, `apcie,t8112`) and its
//! root ports, when the DeviceTree keeps them visible. Prepared bundles hide
//! the controller; a boot with `--wifi-native` or `--wifi-native-port` gives
//! its `compatible` back for port 0 alone (`stela_loader::devices::
//! admit_native_wifi`), so with neither option no board has one.
//!
//! The `reg` layout is the one `AppleT811xPCIe`'s index functions give
//! (26B123 kernelcache, `com.apple.driver.AppleT8112PCIe`):
//! `AppleEmbeddedPCIE::dtRegMapApcieConfigIndex` returns 0 (0xfffffe0009442
//! 1f0), `dtRegMapApcieCommonIndex` 1 (0x...9fa9938), `dtRegMapPMGRFuseIndex`
//! 5 (0x...9fa977c), and for port `n` `dtRegMapPortConfigIndex` `5n + 6`
//! (0x...9fa8df0) and `dtRegMapPortPhyGlueIndex` `5n + 8` (0x...9fa8fe4); the
//! other per-port entries (`5n + 7` LTSSM debug, `5n + 9` PHY IP lanes,
//! `5n + 10` interrupt-to-AXI) sit between them. Entry 2 (the AXI2AF block)
//! spans the PHY entries 3 and 8, 13, 18 and 23, so the model owns their union.
//! The fuse entry is the always-on eFuse block `/arm-io/pmgr` already places
//! (`crate::fuse`), so the controller does not own it.
//!
//! `ranges` rows are seven cells, `apcie`'s `#address-cells` 3 then the
//! parent's 2 and `#size-cells` 2: the PCI space word, the 64-bit PCI
//! address, the 64-bit parent address and the 64-bit size, each 64-bit value
//! low word first as ADT cells are (J473AP: 64-bit prefetchable memory at PCI
//! and CPU 0x6_a000_0000, 32-bit memory at PCI 0xc000_0000 for CPU
//! 0x6_c000_0000).
use super::{Iommu, Node};
use crate::Result;
use alloc::{format, vec::Vec};
use stela_contracts::refuse;

/// The root complex's node.
pub(super) const PATH: &str = "/arm-io/apcie";
/// The root complex's `compatible`.
pub const APCIE: &str = "apcie,t8112";
/// A root port's `compatible`, which `ApplePCIEHostBridge`'s `IONameMatch`
/// takes on the root port's `IOPCIDevice`.
pub const APCIE_BRIDGE: &str = "apcie-bridge";
/// The Wi-Fi function's `compatible` behind port 0 on J473AP.
pub const WLAN_PCIE: &str = "wlan-pcie,bcm4387";

const CONFIG_INDEX: usize = 0;
const COMMON_INDEX: usize = 1;
/// `dtRegMapPhyIndex(0)` (0xfffffe0009fa9af4 takes `2 + n` for the two PHY
/// slots): the block whose word 0 requests and acknowledges the PHY clocks.
const PHY_INDEX: usize = 2;
const FUSE_INDEX: usize = 5;
const PHY_GLUE_OFFSET: usize = 2;
const PORT_FIRST_INDEX: usize = 6;
const PORT_STRIDE: usize = 5;
/// `AppleEmbeddedPCIEPort::initWithAPCIeAndRegistryEntry` refuses a port
/// index of 6 or more (`_portIndex < kAppleEmbeddedPCIEMaxPorts`,
/// 0xfffffe000944e35c).
pub const MAX_PORTS: u32 = 6;

/// The function the model presents behind a root port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// A neutral function no macOS driver claims (`--wifi-native-port`).
    Placeholder,
    /// The BCM4387 Wi-Fi function, when the port's `wlan` child keeps its
    /// `wlan-pcie,bcm4387` (`--wifi-native`).
    Bcm4387,
}

/// The function behind a root port and the DART group its DMA reaches RAM
/// through: the one whose mapper the child's `iommu-parent` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcieEndpoint {
    pub kind: EndpointKind,
    /// Index of the DART group in [`super::Board::darts`].
    pub iommu: usize,
}

/// One root port (`pci-bridgeN`, `apcie-bridge`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciePort {
    /// `apcie-port`.
    pub index: u32,
    /// The port's register block, `reg[5n + 6]`.
    pub registers: u64,
    /// The port's PHY glue lane block, `reg[5n + 8]`.
    pub phy_glue: u64,
    /// The port's AIC input, `interrupts[n]`.
    pub irq: u32,
    /// `msi-vector-base` and `#msi-vectors`.
    pub msi_base: u32,
    pub msi_vectors: u32,
    /// `maximum-link-speed`, the PCIe generation the link trains to (2 when
    /// the node does not say).
    pub max_speed: u32,
    pub endpoint: Option<PcieEndpoint>,
}

/// `/arm-io/apcie`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcieController {
    /// The ECAM window, `reg[0]`.
    pub config: (u64, u64),
    /// The common block, `reg[1]`.
    pub common: u64,
    /// The PHY block, `reg[2]`.
    pub phy: u64,
    /// Every other register window but the fuses, overlapping entries merged.
    pub windows: Vec<(u64, u64)>,
    /// Memory windows as (PCI address, CPU address, bytes).
    pub memory: Vec<(u64, u64, u64)>,
    /// `msi-vector-offset`: the AIC input of MSI vector 0.
    pub msi_offset: u32,
    /// The controller's `#msi-vectors`.
    pub msi_vectors: u32,
    pub ports: Vec<PciePort>,
}

/// The visible `apcie,t8112`, if any.
pub(super) fn pcie_controller(
    io: &Node<'_>,
    translate: &dyn Fn(u64, u64) -> Option<u64>,
    darts: &[Iommu],
) -> Result<Option<PcieController>> {
    let Some(node) = io.child("apcie").filter(|node| node.compatible(APCIE)) else {
        return Ok(None);
    };
    let reg = node
        .pairs("reg")
        .ok_or_else(|| refuse!("{PATH} has no reg", PATH))?;
    let place = |index: usize| -> Result<(u64, u64)> {
        let &(offset, bytes) = reg
            .get(index)
            .ok_or_else(|| refuse!("{PATH} has no reg[{index}]", PATH, index))?;
        translate(offset, bytes)
            .map(|physical| (physical, bytes))
            .ok_or_else(|| {
                refuse!(
                    "{PATH} reg[{index}] lies outside /arm-io ranges",
                    PATH,
                    index
                )
            })
    };
    let config = place(CONFIG_INDEX)?;
    let common = place(COMMON_INDEX)?.0;
    let phy = place(PHY_INDEX)?.0;
    let mut windows = Vec::new();
    for index in 1..reg.len() {
        if index != FUSE_INDEX {
            windows.push(place(index)?);
        }
    }
    let windows = merged(windows);
    let interrupts = node
        .cells32("interrupts")
        .ok_or_else(|| refuse!("{PATH} has no interrupts", PATH))?;
    let msi_offset = node
        .first_u32("msi-vector-offset")
        .ok_or_else(|| refuse!("{PATH} has no msi-vector-offset", PATH))?;
    let msi_vectors = node
        .first_u32("#msi-vectors")
        .ok_or_else(|| refuse!("{PATH} has no #msi-vectors", PATH))?;
    let memory = memory_windows(node.property("ranges").unwrap_or_default())
        .ok_or_else(|| refuse!("{PATH} ranges are not seven-cell PCI rows", PATH))?;
    let mut ports = Vec::new();
    for child in node.children().unwrap_or_default() {
        if !child.compatible(APCIE_BRIDGE) {
            continue;
        }
        let index = child
            .first_u32("apcie-port")
            .filter(|&index| index < MAX_PORTS)
            .ok_or_else(|| refuse!("{PATH} has a root port without a valid apcie-port", PATH))?;
        let irq = *interrupts
            .get(index as usize)
            .ok_or_else(|| refuse!("{PATH} has no interrupt for port {index}", PATH, index))?;
        let first = PORT_FIRST_INDEX + PORT_STRIDE * index as usize;
        let registers = place(first)?.0;
        let phy_glue = place(first + PHY_GLUE_OFFSET)?.0;
        let endpoint = endpoint(&child, darts)
            .map_err(|reason| refuse!("{PATH} port {index}: {reason}", PATH, index, reason))?;
        ports.push(PciePort {
            index,
            registers,
            phy_glue,
            irq,
            msi_base: child.first_u32("msi-vector-base").unwrap_or(0),
            msi_vectors: child.first_u32("#msi-vectors").unwrap_or(0),
            max_speed: child.first_u32("maximum-link-speed").unwrap_or(2),
            endpoint,
        });
    }
    if ports.is_empty() {
        return Err(refuse!("{PATH} has no visible root port", PATH));
    }
    Ok(Some(PcieController {
        config,
        common,
        phy,
        windows,
        memory,
        msi_offset,
        msi_vectors,
        ports,
    }))
}

/// The function behind `port`: the BCM4387 when its first child keeps
/// [`WLAN_PCIE`], the placeholder when the child is hidden, none when the
/// port has no child. Either function needs the DART its child names.
fn endpoint(
    port: &Node<'_>,
    darts: &[Iommu],
) -> core::result::Result<Option<PcieEndpoint>, alloc::string::String> {
    let Some(child) = port
        .children()
        .unwrap_or_default()
        .into_iter()
        .find(|child| {
            child.property("AAPL,unit-string") == Some(b"00000000\0".as_slice())
                && child.property("iommu-parent").is_some()
        })
    else {
        return Ok(None);
    };
    let kind = if child.compatible(WLAN_PCIE) {
        EndpointKind::Bcm4387
    } else {
        EndpointKind::Placeholder
    };
    let parent = child
        .first_u32("iommu-parent")
        .ok_or_else(|| alloc::string::String::from("the function has no iommu-parent"))?;
    let mut owners = darts
        .iter()
        .enumerate()
        .filter(|(_, dart)| {
            dart.runtime_mappers.contains(&parent)
                || dart.mappers.iter().any(|&(phandle, _)| phandle == parent)
        })
        .map(|(index, _)| index);
    let iommu = owners
        .next()
        .ok_or_else(|| format!("iommu-parent {parent:#x} is no visible DART's mapper"))?;
    if owners.next().is_some() {
        return Err(format!("iommu-parent {parent:#x} is ambiguous"));
    }
    Ok(Some(PcieEndpoint { kind, iommu }))
}

/// The windows sorted by address, overlapping ones as their union.
fn merged(mut windows: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    windows.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (start, bytes) in windows {
        match out.last_mut() {
            Some((last, last_bytes)) if start < *last + *last_bytes => {
                *last_bytes = (*last_bytes).max(start + bytes - *last);
            }
            _ => out.push((start, bytes)),
        }
    }
    out
}

/// `ranges` as (PCI address, CPU address, bytes).
fn memory_windows(raw: &[u8]) -> Option<Vec<(u64, u64, u64)>> {
    if !raw.len().is_multiple_of(28) {
        return None;
    }
    let word =
        |row: &[u8], at: usize| u32::from_le_bytes(row[at..at + 4].try_into().expect("cell"));
    let wide =
        |row: &[u8], at: usize| u64::from(word(row, at)) | u64::from(word(row, at + 4)) << 32;
    Some(
        raw.as_chunks::<28>()
            .0
            .iter()
            .map(|row| (wide(&row[..], 4), wide(&row[..], 12), wide(&row[..], 20)))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_windows_merge_and_disjoint_ones_stay() {
        // J473AP: reg[2] (AXI2AF, 0x90000 bytes) spans the PHY reg[3] and
        // the PHY glue reg[8].
        let windows = merged(vec![
            (0x6_8000_0000, 0x4000),
            (0x6_8008_0000, 0x9_0000),
            (0x6_800c_0000, 0x2_8000),
            (0x6_8008_4000, 0x4000),
            (0x6_8c00_0000, 0x4000),
        ]);
        assert_eq!(
            windows,
            [
                (0x6_8000_0000, 0x4000),
                (0x6_8008_0000, 0x9_0000),
                (0x6_8c00_0000, 0x4000)
            ]
        );
    }

    #[test]
    fn j473_ranges_rows_give_both_memory_windows() {
        let cells: [u32; 14] = [
            0x4300_0000,
            0xa000_0000,
            0x6,
            0xa000_0000,
            0x6,
            0x2000_0000,
            0,
            0x0200_0000,
            0xc000_0000,
            0,
            0xc000_0000,
            0x6,
            0x4000_0000,
            0,
        ];
        let raw: Vec<u8> = cells.iter().flat_map(|c| c.to_le_bytes()).collect();
        assert_eq!(
            memory_windows(&raw).unwrap(),
            [
                (0x6_a000_0000, 0x6_a000_0000, 0x2000_0000),
                (0xc000_0000, 0x6_c000_0000, 0x4000_0000)
            ]
        );
        assert!(memory_windows(&raw[..20]).is_none());
    }
}
