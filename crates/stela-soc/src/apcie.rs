//! The T8112 PCIe root complex (`apcie,t8112`) as macOS 27's own
//! `AppleT8112PCIe` and `AppleEmbeddedPCIE` drive it: the common block, the
//! PHY and PHY glue clock handshakes, each root port's register block, the
//! ECAM configuration window, the memory windows its functions' BARs sit in,
//! and the port interrupts and MSIs it raises on the AIC.
//!
//! Every citation is the 26B123 (macOS 27.2) kernelcache
//! (`kernelcache.release.mac14g`), kext `com.apple.driver.AppleT8112PCIe`
//! (`AppleT811xPCIe*`, `AppleT8112PCIe*`) and `com.apple.driver.
//! AppleEmbeddedPCIE`, by function and virtual address. The offsets are the
//! ones Asahi Linux's `drivers/pci/controller/pcie-apple.c` names for the
//! T8103 (`PORT_LTSSMCTL` .. `PORT_RID2SID`, `CORE_RC_CTL`/`CORE_RC_STAT`),
//! which the T8112 driver uses unchanged where it is cited.
//!
//! Bring-up, in the driver's order:
//! - `AppleT8112PCIe::_initializePhy` (0xfffffe0009fab6d4) sets PHY word 0
//!   bit 0 and waits, with no time limit, for bit 2; then bit 1 and bit 3;
//!   then clears bit 7. The PHY block acknowledges each clock request at
//!   once ([`PHY_ACK_SHIFT`]). It then reads two eFuse words (0x490, 0x494;
//!   the field table at 0xfffffe000779d618) into PHY IP lane registers,
//!   which keep what is written.
//! - `_waitForRefclkGood` (0x...9faa098) polls common 0x28 bit 4 with no time
//!   limit; the reference clock is always good here.
//! - `_enableRootComplex` (0x...9fab280) clears common 0x34 bit 0, writes
//!   0x54 = 0x140, sets 0x50 bit 0 (`CORE_RC_CTL_RUN`) and polls 0x58 bit 0
//!   (`CORE_RC_STAT_READY`) with no time limit: ready follows run.
//! - `AppleT811xPCIePort::enablePortHardware` (0x...9fa1710) sets port 0x800
//!   bit 0 (`PORT_APPCLK_EN`, `setPortEnable` 0x...9fa38e0) and waits for
//!   0x804 bit 0 (`PORT_STATUS_READY`), which follows the clock enable.
//!   `_initializeRefclkBuffer` (0x...9fa1c48) requests the lane's clocks in
//!   PHY glue word 0 bits 0 and 1 and waits for bits 2 and 3, as the PHY.
//!   `_initializeRootComplex` (0x...9fa2018) waits for 0x208 bit 2
//!   (`PORT_LINKSTS_BUSY`) to clear: the link is never busy.
//! - `enableInterrupts` (0x...9fa11ac) writes the mask 0x104 (0x27ff, link up
//!   and link down unmasked) and clears 0x100 with 0xd800.
//! - `configMSIRange` (0x...9fa0e08) writes `PORT_MSICFG` 0x124 (bit 0 enable,
//!   vector count log2 at bit 4), `PORT_MSIBASE` 0x128 (base at bit 16) and
//!   `PORT_MSIADDR` 0x168.
//! - `enableLinkTraining` (0xfffffe0009456914) ends with `setLtssmEnable`
//!   (0x...9fa3820), port 0x80 bit 0 (`PORT_LTSSMCTL_START`). A port with a
//!   function trains at once: 0x208 bit 0 (`PORT_LINKSTS_UP`) sets and 0x100
//!   bit 12 (link up, `isLinkUpInterrupt` 0x...9fa164c) raises the port's
//!   interrupt; `getLinkUp` (0x...9fa4188) reads 0x208 bit 0.
//! - A port goes down (`AppleEmbeddedPCIEPort::disableRootPort`,
//!   0xfffffe000945db0c) through the PME_Turn_Off handshake:
//!   `AppleT811xPCIePort::requestPMEToBroadcast` (0x...9fa42b4) sets 0x11 in
//!   port 0x8c, `receivedPMEToAck` (0x...9fa4344) waits for the hardware to
//!   clear bit 0, and `isLinkInL2` (0x...9fa4214) for 0x208 bit 6; each wait
//!   gives up after 10 ms (`waitForPMETOAck` 0x...945e30c, `waitForL2Entry`
//!   0x...945e608). A trained link acknowledges at once and enters L2 until
//!   PERST# or the LTSSM's stop takes it down; an untrained one never does.
//! - `_updateRIDToSIDMappings` (0x...9fa43d0) writes 0x828 + 4i
//!   (`PORT_RID2SID`): bit 31 valid, the DART stream at bit 16, the requester
//!   ID below. A function's DMA takes the stream its requester ID maps to.
//!
//! Configuration requests reach the ECAM window `reg[0]` at
//! `bus << 20 | device << 15 | function << 12 | register`
//! (`AppleEmbeddedPCIE::configSpaceAddressOffset`, 0xfffffe00094491ac). Bus 0
//! holds the root ports, device n being port n; the root port's secondary bus
//! holds its function once the link is up. A request no function answers
//! reads all-ones, as an unsupported request does on PCIe.
//!
//! The registers the bring-up does not test — PHY tunables and lanes, AXI2AF,
//! LTSSM debug, interrupt-to-AXI, the root port's DesignWare port logic —
//! keep what the driver writes: they tune analog and fabric behaviour the
//! emulated link does not have.
pub mod config;
pub mod function;

use alloc::{boxed::Box, collections::BTreeMap, format, string::String, vec::Vec};
use config::ConfigSpace;
use function::Function;
use stela_contracts::bus::{
    Access, AdvancePolicy, Direction, Lifecycle, LifecycleState, MmioDevice, MmioError, Width,
    refuse,
};
use stela_contracts::interrupt::{AicInput, Wire};
use stela_soc_data::board::{PcieController, PciePort};

const NAME: &str = "apcie";

/// Common block (`reg[1]`).
const PHYIF_STAT: u64 = 0x28;
const PHYIF_STAT_REFCLK: u32 = 1 << 4;
const RC_CTL: u64 = 0x50;
const RC_STAT: u64 = 0x58;
const COMMON_BYTES: u64 = 0x4000;

/// PHY word 0 and each lane's PHY glue word 0: clock requests at bits 0 and
/// 1 are acknowledged at bits 2 and 3.
const PHY_ACK_SHIFT: u32 = 2;

/// A root port's register block (`reg[5n + 6]`).
const PORT_BYTES: u64 = 0x8000;
const PORT_LTSSMCTL: u64 = 0x80;
/// PME_Turn_Off request: bit 0 sends it, the hardware clears it on the
/// endpoint's PME_TO_Ack.
const PORT_PME: u64 = 0x8c;
const PME_TURN_OFF: u32 = 1;
const PORT_INTSTAT: u64 = 0x100;
const PORT_INTMSK: u64 = 0x104;
const PORT_INTMSKSET: u64 = 0x108;
const PORT_INTMSKCLR: u64 = 0x10c;
const PORT_MSICFG: u64 = 0x124;
const PORT_LINKSTS: u64 = 0x208;
/// Link status: the link is in L2.
const LINKSTS_L2: u32 = 1 << 6;
const PORT_APPCLK: u64 = 0x800;
const PORT_STATUS: u64 = 0x804;
const PORT_PERST: u64 = 0x814;
const PORT_RID2SID: u64 = 0x828;
/// `_updateRIDToSIDMappings` refuses a slot past `_maxSIDs`; 16 is the
/// T8103's table (`pcie-apple.c` `MAX_RID2SID`).
const RID2SID_SLOTS: u64 = 16;
const INT_LINK_UP: u32 = 1 << 12;
const INT_LINK_DOWN: u32 = 1 << 14;
/// The mask before `enableInterrupts`: every source masked.
const INT_MASK_RESET: u32 = 0xffff_ffff;

/// The root port's identity: Apple's vendor ID and the device ID Asahi's
/// M1 machines report for their root ports. `ApplePCIEHostBridge` matches
/// the port's DeviceTree `compatible`, not its IDs (`IONameMatch
/// apcie-bridge`), and the bring-up traced above reads neither.
const ROOT_VENDOR: u16 = 0x106b;
const ROOT_DEVICE: u16 = 0x100c;
/// The root port's PCI Express capability, where `_initializeRootComplex`
/// finds it (`_expressCapOffset`; its link control at 0x80 and link control
/// 2 at 0xa0, `setDesiredLinkSpeed` 0x...9fa39f8) as on DesignWare cores.
const ROOT_EXPRESS: u16 = 0x70;
const LINK_STATUS: u16 = 0x12;
const LINK_ACTIVE: u16 = 1 << 13;

/// Lines kept for the boot log between drains.
const LOG_LINES: usize = 256;

/// One root port.
struct Port {
    described: PciePort,
    index: u32,
    registers: u64,
    phy_glue: u64,
    irq: AicInput,
    speed: u32,
    held: BTreeMap<u64, u32>,
    status: u32,
    mask: u32,
    link_up: bool,
    /// The endpoint acknowledged PME_Turn_Off: the link is in L2.
    l2: bool,
    root: Box<ConfigSpace>,
    function: Option<Box<dyn Function>>,
    irq_level: bool,
    announced: bool,
    memory_on: bool,
}

impl Port {
    fn new(port: &PciePort, function: Option<Box<dyn Function>>) -> Self {
        let speed = port.max_speed.clamp(1, 4);
        let index = port.index as u8;
        let mut root = ConfigSpace::new(ROOT_VENDOR, ROOT_DEVICE, 1, 0x06_0400, true);
        for bus in config::PRIMARY_BUS..=config::SUBORDINATE_BUS + 1 {
            root.writable8(bus, 0xff);
        }
        root.clear16(0x1e, 0xf900);
        root.writable32(0x20, 0xfff0_fff0);
        root.set32(0x24, 0x0001_0001);
        root.writable32(0x24, 0xfff0_fff0);
        root.writable32(0x28, 0xffff_ffff);
        root.writable32(0x2c, 0xffff_ffff);
        root.writable16(0x3e, 0x0ffb);
        root.power_management(None, 0x40);
        root.express(Some(0x40), ROOT_EXPRESS, 4, speed, index);
        root.set16(ROOT_EXPRESS + LINK_STATUS, speed as u16 | 1 << 4);
        // Port logic the driver tunes (`_applyrcTunables` 0x...9fa3d18 at
        // 0x8bc and 0x890, `enablePortPTM` 0x...9fa2608 at 0x2a0..0x2f4,
        // `setDesiredLinkSpeed` at 0x80c); the extended capability list
        // ends at 0x100.
        root.writable_range(0x104, config::BYTES as u16);
        Self {
            described: port.clone(),
            index: port.index,
            registers: port.registers,
            phy_glue: port.phy_glue,
            irq: AicInput::new(0, port.irq as u16),
            speed,
            held: BTreeMap::new(),
            status: 0,
            mask: INT_MASK_RESET,
            link_up: false,
            l2: false,
            root,
            function,
            irq_level: false,
            announced: false,
            memory_on: false,
        }
    }

    /// Power off or a block reset: the port and its root port return to
    /// their power-on state, the link down with no event, and the function
    /// is reset as PERST# resets it. The interrupt keeps the level it drove
    /// for [`Apcie::update_wires`] to lower.
    fn power_on_reset(&mut self) {
        let mut function = self.function.take();
        if let Some(function) = &mut function {
            function.reset();
        }
        let level = self.irq_level;
        *self = Self::new(&self.described, function);
        self.irq_level = level;
    }

    fn held(&self, offset: u64) -> u32 {
        self.held.get(&offset).copied().unwrap_or(0)
    }

    fn read(&self, offset: u64) -> u32 {
        match offset {
            PORT_INTSTAT => self.status,
            PORT_INTMSK => self.mask,
            PORT_LINKSTS => u32::from(self.link_up) | if self.l2 { LINKSTS_L2 } else { 0 },
            PORT_STATUS => self.held(PORT_APPCLK) & 1,
            _ => self.held(offset),
        }
    }

    fn write(&mut self, offset: u64, value: u32, log: &mut Log) {
        match offset {
            PORT_INTSTAT => self.status &= !value,
            PORT_INTMSK => self.mask = value,
            PORT_INTMSKSET => self.mask |= value,
            PORT_INTMSKCLR => self.mask &= !value,
            PORT_LINKSTS | PORT_STATUS => {}
            _ => {
                let before = self.held(offset);
                self.held.insert(offset, value);
                match offset {
                    PORT_APPCLK if (before ^ value) & 1 != 0 => log.line(format!(
                        "APCIE port {} clock {}\n",
                        self.index,
                        if value & 1 != 0 { "on, ready" } else { "off" }
                    )),
                    PORT_PERST if (before ^ value) & 1 != 0 => {
                        log.line(format!(
                            "APCIE port {} PERST# {}\n",
                            self.index,
                            if value & 1 != 0 {
                                "released"
                            } else {
                                "asserted"
                            }
                        ));
                        if value & 1 == 0 {
                            self.link_down(log, "PERST#");
                        }
                    }
                    PORT_PME if value & PME_TURN_OFF != 0 && self.link_up => {
                        self.held.insert(PORT_PME, value & !PME_TURN_OFF);
                        if !self.l2 {
                            self.l2 = true;
                            log.line(format!(
                                "APCIE port {} PME_Turn_Off acknowledged, link in L2
",
                                self.index
                            ));
                        }
                    }
                    PORT_LTSSMCTL if value & 1 != 0 && !self.link_up => self.train(log),
                    PORT_LTSSMCTL if value & 1 == 0 && self.link_up => {
                        self.link_down(log, "LTSSM stopped")
                    }
                    PORT_MSICFG if (before ^ value) & 1 != 0 => log.line(format!(
                        "APCIE port {} MSI {} vectors={} base={:#x}\n",
                        self.index,
                        if value & 1 != 0 { "on" } else { "off" },
                        1u32 << ((value >> 4) & 7),
                        self.held(PORT_MSICFG + 4) >> 16
                    )),
                    rid if (PORT_RID2SID..PORT_RID2SID + 4 * RID2SID_SLOTS).contains(&rid)
                        && before != value =>
                    {
                        log.line(format!(
                            "APCIE port {} RID2SID[{}] rid={:#06x} sid={} valid={}\n",
                            self.index,
                            (rid - PORT_RID2SID) / 4,
                            value & 0xffff,
                            (value >> 16) & 0xff,
                            value >> 31
                        ))
                    }
                    _ => {}
                }
            }
        }
    }

    /// `PORT_LTSSMCTL_START`: a port with a function trains to its speed.
    fn train(&mut self, log: &mut Log) {
        let Some(function) = &self.function else {
            log.line(format!(
                "APCIE port {} LTSSM started with no function; the link stays down\n",
                self.index
            ));
            return;
        };
        self.link_up = true;
        self.status |= INT_LINK_UP;
        self.root.set16(
            ROOT_EXPRESS + LINK_STATUS,
            self.speed as u16 | 1 << 4 | LINK_ACTIVE,
        );
        log.line(format!(
            "APCIE port {} link up gen{} x1 to {}\n",
            self.index,
            self.speed,
            function.describe()
        ));
    }

    fn link_down(&mut self, log: &mut Log, why: &str) {
        if !self.link_up {
            return;
        }
        self.link_up = false;
        self.l2 = false;
        self.status |= INT_LINK_DOWN;
        self.root
            .set16(ROOT_EXPRESS + LINK_STATUS, self.speed as u16 | 1 << 4);
        if let Some(function) = &mut self.function {
            function.reset();
        }
        self.announced = false;
        self.memory_on = false;
        log.line(format!("APCIE port {} link down ({why})\n", self.index));
    }

    fn secondary(&self) -> u8 {
        self.root.read8(config::SECONDARY_BUS)
    }

    fn subordinate(&self) -> u8 {
        self.root.read8(config::SUBORDINATE_BUS)
    }

    /// The function at `bus`/`device`/`function`, when this port's link
    /// reaches it.
    fn function_at(&mut self, bus: u8, device: u8, number: u8) -> Option<&mut Box<dyn Function>> {
        (self.link_up && bus != 0 && bus == self.secondary() && device == 0 && number == 0)
            .then_some(())?;
        self.function.as_mut()
    }

    /// The stream the requester ID `rid` maps to (`PORT_RID2SID`).
    pub fn stream(&self, rid: u16) -> Option<u32> {
        (0..RID2SID_SLOTS).find_map(|slot| {
            let entry = self.held(PORT_RID2SID + 4 * slot);
            (entry >> 31 == 1 && entry as u16 == rid).then_some((entry >> 16) & 0xff)
        })
    }
}

/// The boot-log lines the controller keeps until they are drained.
#[derive(Default)]
struct Log {
    lines: Vec<String>,
    dropped: u32,
}

impl Log {
    fn line(&mut self, line: String) {
        if self.lines.len() < LOG_LINES {
            self.lines.push(line);
        } else {
            self.dropped += 1;
        }
    }
}

/// The root complex.
pub struct Apcie {
    config: (u64, u64),
    common: u64,
    phy: u64,
    memory: Vec<(u64, u64, u64)>,
    msi_offset: u32,
    common_held: BTreeMap<u64, u32>,
    held: BTreeMap<u64, u32>,
    ports: Vec<Port>,
    log: Log,
    unclaimed: u32,
    lifecycle: LifecycleState,
}

impl Apcie {
    /// The controller `controller` describes, `function` giving each root
    /// port's function.
    pub fn new(
        controller: &PcieController,
        mut function: impl FnMut(&PciePort) -> Option<Box<dyn Function>>,
    ) -> Self {
        let mut log = Log::default();
        let ports = controller
            .ports
            .iter()
            .map(|port| {
                let made = function(port);
                log.line(format!(
                    "APCIE port {} placed: registers={:#x} irq={:#x} speed=gen{} function={}\n",
                    port.index,
                    port.registers,
                    port.irq,
                    port.max_speed,
                    made.as_ref().map_or("none", |made| made.describe())
                ));
                Port::new(port, made)
            })
            .collect();
        Self {
            config: controller.config,
            common: controller.common,
            phy: controller.phy,
            memory: controller.memory.clone(),
            msi_offset: controller.msi_offset,
            common_held: BTreeMap::new(),
            held: BTreeMap::new(),
            ports,
            log,
            unclaimed: 0,
            lifecycle: LifecycleState {
                powered: true,
                clocked: true,
                quiesced: false,
                reset: false,
                retention: false,
            },
        }
    }

    /// The lines for the boot log since the last call, and how many more
    /// were not kept.
    pub fn take_log(&mut self) -> (Vec<String>, u32) {
        let lines = core::mem::take(&mut self.log.lines);
        (lines, core::mem::take(&mut self.log.dropped))
    }

    /// Port `index`'s function, when it has one.
    pub fn function_mut(&mut self, index: u32) -> Option<&mut Box<dyn Function>> {
        self.ports
            .iter_mut()
            .find(|port| port.index == index)?
            .function
            .as_mut()
    }

    /// The DART stream port `index`'s function's DMA takes: the stream its
    /// requester ID (its bus, device 0, function 0) maps to, once the link
    /// is up and bus mastering is on.
    pub fn function_stream(&self, index: u32) -> Option<u32> {
        let port = self.ports.iter().find(|port| port.index == index)?;
        let function = port.function.as_ref()?;
        let master = function.config().read16(config::COMMAND) & config::COMMAND_MASTER != 0;
        (port.link_up && master)
            .then_some(())
            .and_then(|()| port.stream(u16::from(port.secondary()) << 8))
    }

    /// Bring the port interrupts to the registers' state and send the
    /// functions' messages.
    pub fn update_wires(&mut self, access: &mut Access<'_>) {
        for port in &mut self.ports {
            let level = port.status & !port.mask != 0;
            if level != port.irq_level {
                port.irq_level = level;
                access.interrupts.set_level(Wire::Aic(port.irq), level);
            }
            let msi_on = port.held(PORT_MSICFG) & 1 != 0;
            let Some(function) = port.function.as_mut() else {
                continue;
            };
            // A message the port or the function may not send yet is lost,
            // as on PCIe.
            if !function.take_message() {
                continue;
            }
            let config = function.config();
            let master = config.read16(config::COMMAND) & config::COMMAND_MASTER != 0;
            if let Some(data) = config.msi_data()
                && port.link_up
                && msi_on
                && master
            {
                // The AIC latches the rise (`Aic2::message_inputs`).
                let line = AicInput::new(0, (self.msi_offset + u32::from(data)) as u16);
                access.interrupts.set_level(Wire::Aic(line), true);
                access.interrupts.set_level(Wire::Aic(line), false);
            }
        }
    }

    fn in_config(&self, address: u64) -> bool {
        (self.config.0..self.config.0 + self.config.1).contains(&address)
    }

    fn pci_address(&self, address: u64) -> Option<u64> {
        self.memory
            .iter()
            .find(|&&(_, cpu, bytes)| (cpu..cpu + bytes).contains(&address))
            .map(|&(pci, cpu, _)| pci + (address - cpu))
    }

    fn config_read(&mut self, offset: u64, width: Width) -> u32 {
        let (bus, device, number, register) = ecam(offset);
        if bus == 0 {
            return match self
                .ports
                .iter()
                .find(|port| port.index == u32::from(device))
            {
                Some(port) if number == 0 => port.root.read(register, width),
                _ => all_ones(width),
            };
        }
        for port in &mut self.ports {
            let index = port.index;
            let announced = port.announced;
            if let Some(function) = port.function_at(bus, device, number) {
                let value = function.config().read(register, width);
                let describe = function.describe();
                if register == config::VENDOR && !announced {
                    port.announced = true;
                    self.log.line(format!(
                        "APCIE {bus:02x}:00.0 behind port {index} answers {describe}\n"
                    ));
                }
                return value;
            }
        }
        all_ones(width)
    }

    fn config_write(&mut self, offset: u64, width: Width, value: u32) {
        let (bus, device, number, register) = ecam(offset);
        if bus == 0 {
            if let Some(port) = self
                .ports
                .iter_mut()
                .find(|port| port.index == u32::from(device))
                .filter(|_| number == 0)
            {
                let before = (port.secondary(), port.subordinate());
                port.root.write(register, width, value);
                let after = (port.secondary(), port.subordinate());
                if before != after {
                    self.log.line(format!(
                        "APCIE port {} buses secondary={} subordinate={}\n",
                        port.index, after.0, after.1
                    ));
                }
            }
            return;
        }
        for port in &mut self.ports {
            let index = port.index;
            let was_on = port.memory_on;
            if let Some(function) = port.function_at(bus, device, number) {
                if function.config().initiates_flr(register, width, value) {
                    function.reset();
                    port.memory_on = false;
                    self.log.line(format!(
                        "APCIE {bus:02x}:00.0 behind port {index} function level reset\n"
                    ));
                    return;
                }
                let msi_before = function.config().msi_data();
                function.config_mut().write(register, width, value);
                let config = function.config();
                let on = config.read16(config::COMMAND) & config::COMMAND_MEMORY != 0;
                let bars: Vec<String> = (0..6)
                    .filter_map(|bar| config.bar_address(bar))
                    .map(|(base, size)| format!("{base:#x}+{size:#x}"))
                    .collect();
                let msi_data = config.msi_data();
                port.memory_on = on;
                if on && !was_on {
                    self.log.line(format!(
                        "APCIE {bus:02x}:00.0 behind port {index} memory on, BARs {}\n",
                        bars.join(" ")
                    ));
                }
                if msi_data != msi_before
                    && let Some(data) = msi_data
                {
                    self.log.line(format!(
                        "APCIE {bus:02x}:00.0 behind port {index} MSI data {data:#x} (AIC {:#x})\n",
                        self.msi_offset + u32::from(data)
                    ));
                }
                return;
            }
        }
    }

    fn memory_access(
        &mut self,
        address: u64,
        width: Width,
        write: Option<u64>,
    ) -> Result<u64, MmioError> {
        let pci = self.pci_address(address).expect("a memory window address");
        for port in &mut self.ports {
            if !port.link_up {
                continue;
            }
            let Some(function) = port.function.as_mut() else {
                continue;
            };
            let Some((bar, offset)) = function.config().decode(pci) else {
                continue;
            };
            let direction = if write.is_some() {
                Direction::Write
            } else {
                Direction::Read
            };
            return match write {
                Some(value) => function.bar_write(bar, offset, width, value).map(|()| 0),
                None => function.bar_read(bar, offset, width),
            }
            .map_err(|reason| refuse(NAME, address, width, direction, reason));
        }
        // No BAR claims it: an unsupported request, all-ones on read.
        self.unclaimed += 1;
        if self.unclaimed == 1 {
            self.log.line(format!(
                "APCIE memory request at {address:#x} (PCI {pci:#x}) reached no function\n"
            ));
        }
        Ok(width.mask())
    }

    fn register_read(&self, address: u64) -> u32 {
        if let Some(port) = self
            .ports
            .iter()
            .find(|port| (port.registers..port.registers + PORT_BYTES).contains(&address))
        {
            return port.read(address - port.registers);
        }
        if (self.common..self.common + COMMON_BYTES).contains(&address) {
            let offset = address - self.common;
            let held = self.common_held.get(&offset).copied().unwrap_or(0);
            return match offset {
                PHYIF_STAT => held | PHYIF_STAT_REFCLK,
                RC_STAT => self.common_held.get(&RC_CTL).copied().unwrap_or(0) & 1,
                _ => held,
            };
        }
        let held = self.held.get(&address).copied().unwrap_or(0);
        if address == self.phy || self.ports.iter().any(|port| port.phy_glue == address) {
            held & !(0b11 << PHY_ACK_SHIFT) | (held & 0b11) << PHY_ACK_SHIFT
        } else {
            held
        }
    }

    fn register_write(&mut self, address: u64, value: u32) {
        if let Some(port) = self
            .ports
            .iter_mut()
            .find(|port| (port.registers..port.registers + PORT_BYTES).contains(&address))
        {
            let offset = address - port.registers;
            return port.write(offset, value, &mut self.log);
        }
        if (self.common..self.common + COMMON_BYTES).contains(&address) {
            let offset = address - self.common;
            if offset == RC_CTL
                && value & 1 != 0
                && self.common_held.get(&RC_CTL).copied().unwrap_or(0) & 1 == 0
            {
                self.log
                    .line(String::from("APCIE root complex running, ready\n"));
            }
            self.common_held.insert(offset, value);
            return;
        }
        if address == self.phy
            && value & 0b11 != self.held.get(&address).copied().unwrap_or(0) & 0b11
        {
            self.log.line(format!(
                "APCIE PHY clocks requested {:#x}, acknowledged\n",
                value & 0b11
            ));
        }
        self.held.insert(address, value);
    }
}

/// Bus, device, function and register of an ECAM offset.
fn ecam(offset: u64) -> (u8, u8, u8, u16) {
    (
        (offset >> 20) as u8,
        ((offset >> 15) & 0x1f) as u8,
        ((offset >> 12) & 7) as u8,
        (offset & 0xfff) as u16,
    )
}

fn all_ones(width: Width) -> u32 {
    width.mask() as u32
}

/// The PMGR's `APCIE_*` domains: macOS gates them at power off.
impl Lifecycle for Apcie {
    fn check_lifecycle(&self, _: LifecycleState) -> Result<(), stela_contracts::Refusal> {
        Ok(())
    }

    fn set_lifecycle(&mut self, proposed: LifecycleState, access: &mut Access<'_>) {
        let off = self.lifecycle.powered && !proposed.powered && !proposed.retention;
        if off || !self.lifecycle.reset && proposed.reset {
            self.common_held.clear();
            self.held.clear();
            for port in &mut self.ports {
                port.power_on_reset();
            }
            self.log.line(String::from(if off {
                "APCIE powered off\n"
            } else {
                "APCIE reset\n"
            }));
        }
        self.lifecycle = proposed;
        self.update_wires(access);
    }
}

impl MmioDevice for Apcie {
    fn lifecycle(&mut self) -> Option<&mut dyn Lifecycle> {
        Some(self)
    }

    fn advance_policy(&self) -> AdvancePolicy {
        AdvancePolicy::Passive
    }

    fn name(&self) -> &'static str {
        NAME
    }

    fn read(
        &mut self,
        offset: u64,
        width: Width,
        access: &mut Access<'_>,
    ) -> Result<u64, MmioError> {
        let address = offset;
        if self.in_config(address) {
            if width == Width::Double {
                return Err(refuse(
                    NAME,
                    offset,
                    width,
                    Direction::Read,
                    "8-byte configuration read",
                ));
            }
            return Ok(u64::from(self.config_read(address - self.config.0, width)));
        }
        if self.pci_address(address).is_some() {
            let value = self.memory_access(address, width, None)?;
            self.update_wires(access);
            return Ok(value);
        }
        if width != Width::Word {
            return Err(refuse(
                NAME,
                offset,
                width,
                Direction::Read,
                "controller registers are 32-bit",
            ));
        }
        Ok(u64::from(self.register_read(address)))
    }

    fn write(
        &mut self,
        offset: u64,
        width: Width,
        value: u64,
        access: &mut Access<'_>,
    ) -> Result<(), MmioError> {
        let address = offset;
        if self.in_config(address) {
            if width == Width::Double {
                return Err(refuse(
                    NAME,
                    offset,
                    width,
                    Direction::Write,
                    "8-byte configuration write",
                ));
            }
            self.config_write(address - self.config.0, width, value as u32);
        } else if self.pci_address(address).is_some() {
            self.memory_access(address, width, Some(value))?;
        } else if width != Width::Word {
            return Err(refuse(
                NAME,
                offset,
                width,
                Direction::Write,
                "controller registers are 32-bit",
            ));
        } else {
            self.register_write(address, value as u32);
        }
        self.update_wires(access);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
