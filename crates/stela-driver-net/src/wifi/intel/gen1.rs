// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2005-2014, 2018-2026 Intel Corporation
// Copyright (C) 2013-2015 Intel Mobile Communications GmbH
// Copyright (C) 2016-2017 Intel Deutschland GmbH
//! The Dual Band Wireless-AC 3165, an `IWL_DEVICE_7005D` radio beneath
//! Linux's first-generation PCIe transport (`pcie/gen1_2/{trans,tx,rx}.c`)
//! and `mvm`, adapted at the pinned iwlwifi source.
//!
//! Nothing of [`super::boot`] serves it: the host copies its firmware into
//! its SRAM, programs its scheduler and feeds it 256-entry rings of 128-byte
//! descriptors. Two images run in turn, the first to calibrate. The station
//! above is the one mac80211 gives every such radio, `realtek::station`, over
//! [`radio::Radio`].
//!
//! Experimental, behind `--intel-wifi-7000`: [`enabled`] stays false without
//! it, and the function is then left alone.
use core::sync::atomic::{AtomicBool, Ordering};

pub mod attach;
mod card;
pub mod nvm;
pub mod radio;
mod rates;
#[cfg(test)]
mod tests;
mod transport;
mod wire;

/// `iwl_hw_card_ids` of `iwl3165_2ac_cfg`.
pub const DEVICES: [u16; 2] = [0x3165, 0x3166];
/// `IWL7265D_FW_PRE` at `IWL7265D_UCODE_API_MAX`.
pub const FIRMWARE: &str = "iwlwifi-7265D-29.ucode";
const FIRMWARE_API: u32 = 29;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// `--intel-wifi-7000`: let the probe start such a radio.
pub fn enable(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Whether `vendor` and `device` name such a radio.
pub fn is(vendor: u16, device: u16) -> bool {
    vendor == 0x8086 && DEVICES.contains(&device)
}
