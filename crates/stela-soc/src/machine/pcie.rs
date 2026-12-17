//! The PCIe root complex (`crate::apcie`) a `--wifi-native` boot presents,
//! the function behind each root port, and the DART each function's DMA
//! reaches RAM through.

use super::*;
use crate::Result;
use crate::apcie::Apcie;
use crate::apcie::function::{Function, Placeholder};
use crate::bcm4387::Bcm4387;
use stela_contracts::dma::{DmaError, Iommu};
use stela_contracts::refuse;
use stela_soc_data::board::{EndpointKind, PcieController};

/// A modeled function's view of its DART stream: a page the stream does not
/// map fails the transfer, which ends the function's work with a refusal
/// (the BCM4387 falls back to the USB Ethernet bridge, `Bcm4387::service`),
/// and the DART neither records nor signals a fault. macOS's
/// `AppleT8110DART` panics on a translation fault no client handles
/// (`_fatalException`, 26B123 0xfffffe0009f37374), so a ring the modeled
/// firmware misread, or one a restarted driver unmapped, would otherwise
/// stop macOS rather than its native Wi-Fi.
struct Unfaulting<'a>(&'a mut Dart);

impl Iommu for Unfaulting<'_> {
    fn page(&self) -> u64 {
        self.0.page()
    }

    fn translate(
        &mut self,
        memory: &mut dyn Memory,
        stream: usize,
        iova: u64,
        last: u64,
        write: bool,
        _: &mut Access<'_>,
    ) -> core::result::Result<u64, DmaError> {
        self.0.resolve(memory, stream, iova, last, write)
    }
}

/// The MAC the BCM4387 reports until macOS sets its own (`cur_etheraddr`):
/// locally administered, so it never claims a vendor's address.
const WLAN_MAC: [u8; 6] = [0x02, 0x53, 0x54, 0x4d, 0x42, 0x01];

/// The root complex and, per root port with a function, the DART its DMA
/// goes through.
pub(super) struct PcieMaster {
    pub(super) apcie: DeviceId,
    pub(super) darts: Vec<(u32, DeviceId)>,
}

/// The addresses from the first of the memory windows `memory` to the end
/// of the last, whichever macOS places the chip's registers in: J473's are
/// in the second.
fn chip_window(memory: &[(u64, u64, u64)]) -> (u64, u64) {
    let start = memory.iter().map(|&(_, cpu, _)| cpu).min().unwrap_or(0);
    let end = memory.iter().map(|&(_, cpu, bytes)| cpu + bytes).max();
    (start, end.unwrap_or(start) - start)
}

impl AppleDevices {
    /// Place `controller`, each port's function reaching RAM through the
    /// DART `darts` gives for that port.
    pub fn add_pcie(&mut self, controller: &PcieController, darts: &[(u32, DartId)]) -> Result<()> {
        if self.pcie.is_some() {
            return Err(refuse!("the board has a second PCIe root complex"));
        }
        let apcie = Apcie::new(controller, |port| match port.endpoint?.kind {
            EndpointKind::Placeholder => Some(Box::new(Placeholder::new()) as Box<dyn Function>),
            EndpointKind::Bcm4387 => Some(Box::new(Bcm4387::new(WLAN_MAC)) as Box<dyn Function>),
        });
        let device = self.bus.add(Box::new(apcie));
        // The model decodes absolute addresses: each window's device offset
        // is its guest physical address. A register window owns only what
        // the banks placed before it leave: J473AP's window at 0x6_8c00_0000
        // is also the PMGR's fabric bridge for the root complex, whose
        // described words the bridge model serves.
        for &(physical, bytes) in &controller.windows {
            self.bus
                .map_gaps(device, physical, bytes, physical)
                .map_err(|error| refuse!("PCIe window placement: {error}", ?error))?;
        }
        let spaces = core::iter::once(controller.config).chain(
            controller
                .memory
                .iter()
                .map(|&(_, cpu, bytes)| (cpu, bytes)),
        );
        for (physical, bytes) in spaces {
            self.bus
                .map(device, physical, bytes, physical)
                .map_err(|error| refuse!("PCIe window placement: {error}", ?error))?;
        }
        // A crash of macOS's Wi-Fi driver is told from the faults of the
        // process that drives the chip.
        let wlan = controller.ports.iter().any(|port| {
            port.endpoint
                .is_some_and(|endpoint| matches!(endpoint.kind, EndpointKind::Bcm4387))
        });
        if wlan {
            let (start, bytes) = chip_window(&controller.memory);
            stela_engine::machine::engine::user_faults::watch(start, bytes);
        }
        self.register_power_device(controller.config.0, device, false)?;
        if let Some(Controller::V2(id)) = self.aic
            && let Some(aic) = self.bus.device_mut::<Aic2>(id)
        {
            aic.message_inputs(controller.msi_offset, controller.msi_vectors);
        }
        self.pcie = Some(PcieMaster {
            apcie: device,
            darts: darts.iter().map(|&(port, dart)| (port, dart.0)).collect(),
        });
        Ok(())
    }

    /// Each function's DMA work, through the DART stream its requester ID
    /// maps to, then the wires it changed. A function whose port has no
    /// mapping or bus mastering yet waits.
    pub(super) fn transfer_pcie(
        &mut self,
        cpu: usize,
        memory: &mut dyn Memory,
        now: u64,
    ) -> Result<(), DeviceError> {
        let Some(master) = &self.pcie else {
            return Ok(());
        };
        let apcie_id = master.apcie;
        let routes = master.darts.clone();
        for (port, dart_id) in routes {
            let (apcie, dart) = self
                .bus
                .pair_mut::<Apcie, Dart>(apcie_id, dart_id)
                .expect("a PCIe master names its root complex and a DART");
            let Some(stream) = apcie.function_stream(port) else {
                continue;
            };
            let Some(function) = apcie.function_mut(port) else {
                continue;
            };
            function.note_time(now);
            if !function.pending() {
                continue;
            }
            let mut access = Access::new(cpu, now, &mut self.latch);
            let result = {
                let mut stream_view = Unfaulting(dart);
                let mut dma = stela_contracts::dma::Port {
                    iommu: &mut stream_view,
                    stream: stream as usize,
                    memory,
                    access: &mut access,
                };
                function.service(&mut dma)
            };
            apcie.update_wires(&mut access);
            result.map_err(DeviceError::TransferRefused)?;
        }
        Ok(())
    }

    /// The BCM4387 behind port `index`, when the board presents one, for the
    /// boot's bridge to the host's radio.
    pub fn wlan_mut(&mut self, index: u32) -> Option<&mut Bcm4387> {
        let master = self.pcie.as_ref()?;
        self.bus
            .device_mut::<Apcie>(master.apcie)?
            .function_mut(index)?
            .as_any_mut()
            .downcast_mut::<Bcm4387>()
    }

    /// The BCM4387 while the guest's network is its, not the USB Ethernet
    /// bridge's (`Bcm4387::carrying`).
    pub fn wlan_active(&mut self) -> Option<&mut Bcm4387> {
        self.wlan_mut(0).filter(|chip| chip.carrying())
    }

    /// Whether the board presents the BCM4387.
    pub fn wlan_present(&mut self) -> bool {
        self.wlan_mut(0).is_some()
    }

    /// Answer the BCM4387's scans and joins from the host station as `view`
    /// shows it (`Bcm4387::serve`), and what the station is to do for the
    /// guest; nothing without the native Wi-Fi function.
    pub fn wlan_serve(
        &mut self,
        view: &crate::bcm4387::host::HostView<'_>,
    ) -> Vec<crate::bcm4387::host::HostCommand> {
        self.wlan_mut(0)
            .map(|chip| chip.serve(view))
            .unwrap_or_default()
    }

    /// The root complex's boot-log lines since the last call.
    pub fn take_pcie_log(&mut self) -> Vec<String> {
        let Some(master) = &self.pcie else {
            return Vec::new();
        };
        let Some(apcie) = self.bus.device_mut::<Apcie>(master.apcie) else {
            return Vec::new();
        };
        let (mut lines, dropped) = apcie.take_log();
        if dropped > 0 {
            lines.push(format!("APCIE {dropped} more lines not kept\n"));
        }
        let ports: Vec<u32> = master.darts.iter().map(|&(port, _)| port).collect();
        for port in ports {
            if let Some(chip) = apcie
                .function_mut(port)
                .and_then(|function| function.as_any_mut().downcast_mut::<Bcm4387>())
            {
                lines.extend(chip.take_trace());
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::chip_window;

    /// The crash log watches the dext's doorbell of a real boot.
    #[test]
    fn the_watched_window_holds_the_chip_s_registers() {
        let (start, bytes) = chip_window(&[
            (0x6_a000_0000, 0x6_a000_0000, 0x2000_0000),
            (0xc000_0000, 0x6_c000_0000, 0x4000_0000),
        ]);
        assert!((start..start + bytes).contains(&0x6_c100_2140));
        assert_eq!(chip_window(&[]), (0, 0));
    }
}
