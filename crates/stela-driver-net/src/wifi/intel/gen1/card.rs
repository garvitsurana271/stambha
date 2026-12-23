// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2003-2015, 2018-2026 Intel Corporation
// Copyright (C) 2013-2015 Intel Mobile Communications GmbH
// Copyright (C) 2016-2017 Intel Deutschland GmbH
//! The card itself: its power, its internal buses, the copy of a firmware
//! image into its SRAM, and its stop. `pcie/gen1_2/trans.c` in its order.
use super::super::boot::BootIo;
use alloc::{format, string::String};

type Result<T> = core::result::Result<T, String>;

const HW_IF_CONFIG: u32 = 0x000;
const INT_COALESCING: u32 = 0x004;
pub(super) const INT: u32 = 0x008;
const INT_MASK: u32 = 0x00c;
const FH_INT: u32 = 0x010;
const RESET: u32 = 0x020;
const GP_CNTRL: u32 = 0x024;
const HW_REV: u32 = 0x028;
const GIO_REG: u32 = 0x03c;
const DRV_GP1_CLR: u32 = 0x05c;
const MBOX_SET: u32 = 0x088;
const MAC_SHADOW: u32 = 0x0a8;
const GIO_CHICKEN: u32 = 0x100;
const DBG_HPET_MEM: u32 = 0x240;
const DBG_LINK_PWR: u32 = 0x250;

const HAP_WAKE: u32 = 0x0008_0000;
const PCI_OWN_SET: u32 = 0x0040_0000;
const WAKE_ME: u32 = 0x0800_0000;
const OS_ALIVE: u32 = 1 << 5;
const SW_RESET: u32 = 0x80;
const MASTER_DISABLED: u32 = 0x100;
const STOP_MASTER: u32 = 0x200;
const CLOCK_READY: u32 = 1;
const INIT_DONE: u32 = 4;
const ACCESS_REQ: u32 = 8;
const GOING_TO_SLEEP: u32 = 0x10;
const RADIO_ALLOWED: u32 = 0x0800_0000;
const SW_RFKILL: u32 = 2;
const CMD_BLOCKED: u32 = 4;

/// `CSR_INT`'s bits.
pub(super) const INT_FH_TX: u32 = 1 << 27;
const INT_HW_ERR: u32 = 1 << 29;
const INT_SW_ERR: u32 = 1 << 25;
const FH_TX_CHANNELS: u32 = 3;

const MEM_RADDR: u32 = 0x40c;
const MEM_WADDR: u32 = 0x410;
const MEM_WDAT: u32 = 0x418;
const MEM_RDAT: u32 = 0x41c;
const PRPH_WADDR: u32 = 0x444;
const PRPH_RADDR: u32 = 0x448;
const PRPH_WDAT: u32 = 0x44c;
const PRPH_RDAT: u32 = 0x450;
const WRPTR: u32 = 0x460;

const APMG_CLK_EN: u32 = 0x3004;
const APMG_CLK_DIS: u32 = 0x3008;
const APMG_PS_CTRL: u32 = 0x300c;
const APMG_PCIDEV_STT: u32 = 0x3010;
const APMG_RTC_INT_STT: u32 = 0x301c;
const DMA_CLK_RQT: u32 = 0x200;
const L1_ACT_DIS: u32 = 0x800;
const LMPM_CHICK: u32 = 0xa0_1ff8;

const SCD: u32 = 0xa0_2c00;
const SCD_TXFACT: u32 = SCD + 0x10;
/// The receive channel's registers, the transmit channels' and the one that
/// carries firmware.
const RSCSR_STATUS: u32 = 0x1bc0;
const RSCSR_BASE: u32 = 0x1bc4;
const RSCSR_WPTR: u32 = 0x1bc8;
const RSCSR_RDPTR: u32 = 0x1bcc;
const RCSR_CONFIG: u32 = 0x1c00;
const RCSR_WPTR: u32 = 0x1c08;
const RCSR_FLUSH: u32 = 0x1c10;
const RSSR_STATUS: u32 = 0x1c44;
const TSSR_STATUS: u32 = 0x1eb0;
const TX_CHICKEN: u32 = 0x1e98;
const KEEP_WARM: u32 = 0x197c;
const SERVICE_SRAM: u32 = 0x19c8;
const SERVICE_TFDIB0: u32 = 0x1948;
const SERVICE_TFDIB1: u32 = 0x194c;
const SERVICE_CONFIG: u32 = 0x1e20;
const SERVICE_STATUS: u32 = 0x1e28;

/// `FH_MEM_TB_MAX_LENGTH`, the most one firmware copy carries.
pub(super) const COPY_BYTES: usize = 0x2_0000;
/// `num_of_queues` of the 7000 family.
pub(super) const QUEUES: u32 = 31;
/// `IWL_MVM_DQA_CMD_QUEUE` and `IWL_MVM_TX_FIFO_CMD`.
const COMMAND_QUEUE: u32 = 0;
const COMMAND_FIFO: u32 = 7;

/// `FH_MEM_CBBC_QUEUE`.
const fn ring_base(queue: u32) -> u32 {
    match queue {
        0..=15 => 0x19d0 + 4 * queue,
        16..=19 => 0x1bf0 + 4 * (queue - 16),
        _ => 0x1b20 + 4 * (queue - 20),
    }
}

const fn transmit_config(channel: u32) -> u32 {
    0x1d00 + 0x20 * channel
}

/// Where the card finds what it shares with the host.
pub(super) struct Shared {
    pub keep_warm: u64,
    /// `TFD` rings, one address per queue.
    pub rings: [u64; QUEUES as usize],
    pub byte_counts: u64,
    pub receive_ring: u64,
    pub receive_status: u64,
}

/// The function's registers, which nothing else reaches.
pub(super) struct Card<Q> {
    pub(super) io: Q,
    revision: u32,
    /// `CSR_GP_CNTRL`'s access request is up, so the MAC does not sleep.
    held: bool,
}

impl<Q: BootIo> Card<Q> {
    pub(super) fn new(io: Q) -> Result<Self> {
        let mut card = Self {
            io,
            revision: 0,
            held: false,
        };
        card.revision = card.read(HW_REV)?;
        if card.revision == u32::MAX {
            return Err(String::from("the card's registers read all-ones"));
        }
        Ok(card)
    }

    pub(super) fn revision(&self) -> u32 {
        self.revision
    }

    pub(super) fn read(&mut self, register: u32) -> Result<u32> {
        self.io
            .read32(register)
            .map_err(|error| format!("read of {register:#x}: {error:?}"))
    }

    pub(super) fn write(&mut self, register: u32, value: u32) -> Result<()> {
        self.io
            .write32(register, value)
            .map_err(|error| format!("write of {register:#x}: {error:?}"))
    }

    pub(super) fn wait(&mut self, microseconds: u32) -> Result<()> {
        self.io
            .delay_us(microseconds)
            .map_err(|error| format!("delay: {error:?}"))
    }

    fn update(&mut self, register: u32, clear: u32, set: u32) -> Result<()> {
        let value = self.read(register)?;
        self.write(register, (value & !clear) | set)
    }

    /// `iwl_poll_bits_mask`: whether `register & mask` came to be `wanted`.
    fn poll(&mut self, register: u32, mask: u32, wanted: u32, microseconds: u32) -> Result<bool> {
        let mut waited = 0;
        loop {
            if self.read(register)? & mask == wanted {
                return Ok(true);
            }
            if waited >= microseconds {
                return Ok(false);
            }
            self.wait(10)?;
            waited += 10;
        }
    }

    /// `__iwl_trans_pcie_grab_nic_access`, kept until [`Self::let_go`]: this
    /// radio's `apmg_wake_up_wa` wants the MAC awake while commands run, and
    /// a desktop radio has no reason to let it sleep between them.
    pub(super) fn hold(&mut self) -> Result<()> {
        self.update(GP_CNTRL, 0, ACCESS_REQ)?;
        if !self.poll(GP_CNTRL, CLOCK_READY | GOING_TO_SLEEP, CLOCK_READY, 15_000)? {
            let state = self.read(GP_CNTRL)?;
            return Err(format!("the card did not wake (GP_CNTRL {state:#010x})"));
        }
        self.held = true;
        Ok(())
    }

    fn let_go(&mut self) -> Result<()> {
        self.held = false;
        self.update(GP_CNTRL, ACCESS_REQ, 0)
    }

    fn awake(&self) -> Result<()> {
        if self.held {
            Ok(())
        } else {
            Err(String::from("an internal access while the card may sleep"))
        }
    }

    pub(super) fn read_prph(&mut self, address: u32) -> Result<u32> {
        self.awake()?;
        self.write(PRPH_RADDR, (address & 0xf_ffff) | (3 << 24))?;
        self.read(PRPH_RDAT)
    }

    pub(super) fn write_prph(&mut self, address: u32, value: u32) -> Result<()> {
        self.awake()?;
        self.write(PRPH_WADDR, (address & 0xf_ffff) | (3 << 24))?;
        self.write(PRPH_WDAT, value)
    }

    fn update_prph(&mut self, address: u32, clear: u32, set: u32) -> Result<()> {
        let value = self.read_prph(address)?;
        self.write_prph(address, (value & !clear) | set)
    }

    fn write_memory(&mut self, address: u32, words: impl Iterator<Item = u32>) -> Result<()> {
        self.awake()?;
        self.write(MEM_WADDR, address)?;
        for word in words {
            self.write(MEM_WDAT, word)?;
        }
        Ok(())
    }

    pub(super) fn read_memory<const N: usize>(&mut self, address: u32) -> Result<[u32; N]> {
        self.awake()?;
        self.write(MEM_RADDR, address)?;
        let mut words = [0; N];
        for word in &mut words {
            *word = self.read(MEM_RDAT)?;
        }
        Ok(words)
    }

    /// `iwl_pcie_set_hw_ready`.
    fn ready(&mut self) -> Result<bool> {
        self.update(HW_IF_CONFIG, 0, PCI_OWN_SET)?;
        let ready = self.poll(HW_IF_CONFIG, PCI_OWN_SET, PCI_OWN_SET, 50)?;
        if ready {
            self.update(MBOX_SET, 0, OS_ALIVE)?;
        }
        Ok(ready)
    }

    /// `iwl_pcie_prepare_card_hw`.
    fn prepare(&mut self) -> Result<()> {
        if self.ready()? {
            return Ok(());
        }
        // CSR_RESET_LINK_PWR_MGMT_DISABLED.
        self.update(DBG_LINK_PWR, 0, 0x8000_0000)?;
        self.wait(1_000)?;
        for _ in 0..10 {
            self.update(HW_IF_CONFIG, 0, WAKE_ME)?;
            for _ in 0..150 {
                if self.ready()? {
                    return Ok(());
                }
                self.wait(1_000)?;
            }
            self.wait(25_000)?;
        }
        Err(String::from("the card did not become ready for the host"))
    }

    fn reset(&mut self) -> Result<()> {
        self.update(RESET, 0, SW_RESET)?;
        self.wait(5_000)
    }

    /// `iwl_trans_pcie_start_hw`, less the APM that [`Self::begin`] starts.
    pub(super) fn claim(&mut self) -> Result<()> {
        self.prepare()?;
        self.reset()?;
        self.prepare()
    }

    /// Whether nothing switched the radio off, `CSR_GP_CNTRL`'s RF-kill line.
    pub(super) fn radio_allowed(&mut self) -> Result<bool> {
        Ok(self.read(GP_CNTRL)? & RADIO_ALLOWED != 0)
    }

    /// `iwl_pcie_apm_init`.
    fn power_up(&mut self) -> Result<()> {
        // DIS_L0S_EXIT_TIMER, then L1A_NO_L0S_RX.
        self.update(GIO_CHICKEN, 0, 0x2000_0000)?;
        self.update(GIO_CHICKEN, 0, 0x0080_0000)?;
        self.update(DBG_HPET_MEM, 0, 0xffff_0000)?;
        self.update(HW_IF_CONFIG, 0, HAP_WAKE)?;
        // `iwl_pcie_apm_config`: L0s off, as Linux always leaves it.
        self.update(GIO_REG, 0, 2)?;
        self.update(GP_CNTRL, 0, INIT_DONE)?;
        if !self.poll(GP_CNTRL, CLOCK_READY, CLOCK_READY, 25_000)? {
            return Err(String::from("the card's clock did not start"));
        }
        self.hold()?;
        self.write_prph(APMG_CLK_EN, DMA_CLK_RQT)?;
        self.wait(20)?;
        self.update_prph(APMG_PCIDEV_STT, 0, L1_ACT_DIS)?;
        // Clear the RF-kill interrupt a stop leaves pending.
        self.write_prph(APMG_RTC_INT_STT, 0x1000_0000)
    }

    /// `iwl_mvm_nic_config`, whose radio type, step and dash come from
    /// `phy_sku`, the image's own `FW_PHY_CFG`.
    fn configure(&mut self, phy_sku: u32) -> Result<()> {
        let kind = phy_sku & 3;
        let step = (phy_sku >> 2) & 3;
        let dash = (phy_sku >> 4) & 3;
        let value = (self.revision & 0xf) | (kind << 10) | (step << 14) | (dash << 12) | 0x200;
        self.update(HW_IF_CONFIG, 0xff0f, value)?;
        // Keep PCIe power-down from resetting the card early.
        self.update_prph(APMG_PS_CTRL, 0, 0x0040_0000)
    }

    /// `iwl_pcie_rx_hw_init`: 256 buffers of 4 KiB.
    fn start_receive(&mut self, shared: &Shared) -> Result<()> {
        self.write(RCSR_CONFIG, 0)?;
        self.write(RCSR_WPTR, 0)?;
        self.write(RCSR_FLUSH, 0)?;
        self.write(RSCSR_RDPTR, 0)?;
        self.write(RSCSR_WPTR, 0)?;
        self.write(RSCSR_BASE, (shared.receive_ring >> 8) as u32)?;
        self.write(RSCSR_STATUS, (shared.receive_status >> 4) as u32)?;
        self.write(
            RCSR_CONFIG,
            0x8000_0000 | 4 | 0x1000 | (0x11 << 4) | (8 << 20),
        )?;
        self.io
            .write8(INT_COALESCING, 0x40)
            .map_err(|error| format!("coalescing: {error:?}"))
    }

    /// Give the card receive buffers up to `index`, in eights.
    pub(super) fn offer(&mut self, index: u32) -> Result<()> {
        self.write(RSCSR_WPTR, index & !7)
    }

    /// `iwl_pcie_tx_init`.
    fn start_transmit(&mut self, shared: &Shared) -> Result<()> {
        self.write_prph(SCD_TXFACT, 0)?;
        self.write(KEEP_WARM, (shared.keep_warm >> 4) as u32)?;
        for (queue, ring) in (0..QUEUES).zip(shared.rings) {
            self.write(ring_base(queue), (ring >> 8) as u32)?;
        }
        // Automatic activation, and more than 20 queues.
        self.update_prph(SCD + 0x1a8, 0, (1 << 18) | 1)
    }

    /// `iwl_trans_pcie_start_fw` as far as the copy of the image: the card is
    /// powered, its rings are set, and its processor still waits.
    pub(super) fn begin(&mut self, shared: &Shared, phy_sku: u32) -> Result<()> {
        self.prepare()?;
        self.write(INT, u32::MAX)?;
        self.write(INT_MASK, 0)?;
        self.write(DRV_GP1_CLR, SW_RFKILL)?;
        self.write(DRV_GP1_CLR, CMD_BLOCKED)?;
        self.write(INT, u32::MAX)?;
        self.power_up()?;
        // `iwl_pcie_set_pwr`: main power.
        self.update_prph(APMG_PS_CTRL, 0x0300_0000, 0)?;
        self.configure(phy_sku)?;
        self.start_receive(shared)?;
        self.start_transmit(shared)?;
        self.update(MAC_SHADOW, 0, 0x800f_ffff)?;
        self.write(INT_MASK, INT_FH_TX)?;
        self.write(DRV_GP1_CLR, SW_RFKILL)?;
        self.write(DRV_GP1_CLR, SW_RFKILL)
    }

    /// `iwl_pcie_load_firmware_chunk`: `bytes` at `source` to `target`.
    pub(super) fn copy(&mut self, target: u32, source: u64, bytes: u32) -> Result<()> {
        self.awake()?;
        let extended = (0x4_0000..=0x5_7fff).contains(&target);
        if extended {
            self.update_prph(LMPM_CHICK, 0, 1)?;
        }
        self.write(SERVICE_CONFIG, 0)?;
        self.write(SERVICE_SRAM, target)?;
        self.write(SERVICE_TFDIB0, source as u32)?;
        self.write(SERVICE_TFDIB1, (((source >> 32) as u32) << 28) | bytes)?;
        self.write(SERVICE_STATUS, (1 << 20) | (1 << 12) | 3)?;
        self.write(SERVICE_CONFIG, 0x8000_0000 | 0x0010_0000)?;
        for _ in 0..500_000 {
            let cause = self.read(INT)?;
            if cause == u32::MAX {
                return Err(String::from("the card left the bus"));
            }
            if cause & INT_FH_TX != 0 {
                self.write(FH_INT, FH_TX_CHANNELS)?;
                self.write(INT, INT_FH_TX)?;
                if extended {
                    self.update_prph(LMPM_CHICK, 1, 0)?;
                }
                return Ok(());
            }
            self.wait(10)?;
        }
        Err(format!("firmware bytes for {target:#x} were never taken"))
    }

    /// Release the processor onto the image in its SRAM.
    pub(super) fn run(&mut self) -> Result<()> {
        self.let_go()?;
        self.write(INT, u32::MAX)?;
        self.write(FH_INT, u32::MAX)?;
        self.write(RESET, 0)
    }

    /// `iwl_pcie_tx_start`, once the image is alive: its scheduler, with the
    /// command queue on it, and the transmit channels.
    pub(super) fn start_scheduler(&mut self, shared: &Shared) -> Result<()> {
        self.hold()?;
        let base = self.read_prph(SCD)?;
        // SCD_TRANS_TBL_OFFSET_QUEUE(31).
        let end = (0x7e0 + QUEUES * 2) & 0xfffc;
        self.write_memory(base + 0x600, (0x600..end).step_by(4).map(|_| 0))?;
        self.write_prph(SCD + 0x08, (shared.byte_counts >> 10) as u32)?;
        // `scd_chain_ext_wa`.
        self.write_prph(SCD + 0x244, 0)?;
        // `iwl_trans_pcie_txq_enable` of the command queue.
        let status = SCD + 0x10c + 4 * COMMAND_QUEUE;
        self.write_prph(SCD + 0x254, 0)?;
        self.write_prph(status, 1 << 19)?;
        self.update_prph(SCD + 0x248, 1 << COMMAND_QUEUE, 0)?;
        self.advance(COMMAND_QUEUE, 0)?;
        self.write_prph(SCD + 0x68 + 4 * COMMAND_QUEUE, 0)?;
        self.write_memory(
            base + 0x600 + 8 * COMMAND_QUEUE,
            [0, 64 | (64 << 16)].into_iter(),
        )?;
        self.write_prph(status, (1 << 3) | COMMAND_FIFO | (1 << 4) | 0x017f_0000)?;
        self.write_prph(SCD + 0x254, 1 << COMMAND_QUEUE)?;
        self.write_prph(SCD_TXFACT, 0xff)?;
        for channel in 0..8 {
            self.write(transmit_config(channel), 0x8000_0008)?;
        }
        self.update(TX_CHICKEN, 0, 2)?;
        self.update_prph(APMG_PCIDEV_STT, L1_ACT_DIS, 0)
    }

    /// Tell the card `queue` holds descriptors up to `index`.
    pub(super) fn advance(&mut self, queue: u32, index: u32) -> Result<()> {
        self.write(WRPTR, index | (queue << 8))
    }

    /// What the card interrupted for since the last look, acknowledged. An
    /// error names what stopped it.
    pub(super) fn causes(&mut self) -> Result<u32> {
        let cause = self.read(INT)?;
        if cause == 0 {
            return Ok(0);
        }
        if cause == u32::MAX {
            return Err(String::from("the card left the bus"));
        }
        let transfers = self.read(FH_INT)?;
        self.write(FH_INT, transfers)?;
        self.write(INT, cause)?;
        if cause & INT_HW_ERR != 0 {
            return Err(String::from("the card reported a hardware error"));
        }
        if cause & INT_SW_ERR != 0 {
            return Err(String::from("the card's firmware stopped itself"));
        }
        Ok(cause)
    }

    /// `_iwl_trans_pcie_stop_device`. Returns only once the card has stopped
    /// reaching the host's memory; an error leaves that unproven.
    pub(super) fn stop(&mut self) -> Result<()> {
        self.write(INT_MASK, 0)?;
        // With the MAC asleep or its clock off nothing of it runs, but the
        // proof below needs it awake.
        let awake = self.held || self.hold().is_ok();
        let mut idle = true;
        if awake {
            self.write_prph(SCD_TXFACT, 0)?;
            for channel in 0..8 {
                self.write(transmit_config(channel), 0)?;
            }
            let all = 0xff << 16;
            idle &= self.poll(TSSR_STATUS, all, all, 5_000)?;
            self.write(RCSR_CONFIG, 0)?;
            idle &= self.poll(RSSR_STATUS, 0x0100_0000, 0x0100_0000, 1_000)?;
            self.write_prph(APMG_CLK_DIS, DMA_CLK_RQT)?;
            self.wait(5)?;
        }
        self.let_go()?;
        // `iwl_pcie_apm_stop_master`: no PCIe request of the card's own after.
        self.update(RESET, 0, STOP_MASTER)?;
        let stopped = self.poll(RESET, MASTER_DISABLED, MASTER_DISABLED, 1_000)?;
        self.reset()?;
        self.update(GP_CNTRL, INIT_DONE, 0)?;
        self.reset()?;
        self.write(INT, u32::MAX)?;
        if stopped || (awake && idle) {
            Ok(())
        } else {
            Err(String::from("the card did not confirm that it stopped"))
        }
    }
}
