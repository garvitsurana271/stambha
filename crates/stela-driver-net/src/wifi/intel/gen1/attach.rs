// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright (C) 2005-2014, 2018-2026 Intel Corporation
//! One claimed Wireless-AC 3165 taken from its registers to a kept station.
use super::{
    super::{
        boot::BootIo,
        firmware::{self as image, Firmware},
    },
    FIRMWARE, FIRMWARE_API,
    radio::{Found, Radio},
};
use crate::{
    Clock,
    bus::dma::{mapping::DmaDomain, memory::PageSource},
    firmware::{ErrorKind, Provider, Requirement, Target},
    wifi::{
        network::Network,
        realtek::station::{self, Rtl8822c, Wifi},
        regulatory::database::{self, Database},
    },
};
use alloc::{format, string::String, sync::Arc};
use core::fmt;
use stela_driver_base::entropy::Entropy;

/// What a station needs of the machine around it.
pub struct Inputs {
    /// The function's PCI device ID.
    pub device: u16,
    pub firmware: &'static dyn Provider,
    pub pages: &'static dyn PageSource,
    pub clock: Clock,
    pub database: Database,
    pub network: Network,
    /// The source of the station's handshake nonces.
    pub entropy: Arc<dyn Entropy>,
}

/// Why the function did not reach a station. The card is stopped by then, or
/// what it may still reach stays held.
#[derive(Debug)]
pub enum AttachError {
    /// No regulatory database loaded, so the radio may not transmit.
    NoRegulatoryDatabase,
    /// regulatory.db holds no usable rules for the network's country.
    Country([u8; 2], database::Error),
    /// The handoff carries no `iwlwifi-7265D-29.ucode`.
    Resource(ErrorKind),
    Firmware(image::Error),
    BringUp(String),
    /// No access to the registers.
    Boot(super::super::boot::Error),
    Station(station::Error),
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRegulatoryDatabase => f.write_str("no regulatory database"),
            Self::Country(alpha2, error) => write!(
                f,
                "regulatory.db country {}: {error:?}",
                alpha2.escape_ascii()
            ),
            Self::Resource(kind) => write!(f, "{FIRMWARE}: {kind:?}"),
            Self::Firmware(error) => write!(f, "{FIRMWARE}: {error:?}"),
            Self::BringUp(error) => write!(f, "bring-up: {error}"),
            Self::Boot(error) => write!(f, "registers: {error:?}"),
            Self::Station(error) => write!(f, "station: {error}"),
        }
    }
}

/// What the loader keeps the image of `hardware` under
/// (`stela_loader::host_firmware::recipes`).
fn requirement(hardware: &str) -> Requirement<'_> {
    Requirement {
        name: FIRMWARE,
        target: Target {
            driver: "wifi-intel",
            hardware,
            revision: "linux-firmware",
            board: None,
        },
        minimum_bytes: image::HEADER_BYTES + image::TLV_HEADER_BYTES,
    }
}

/// Bring up the function `io` reaches and keep it connected to
/// `inputs.network`.
///
/// # Safety
/// `io` reaches the BAR0 of a claimed, quiet function of [`super::DEVICES`],
/// with memory decoding and bus mastering on and its interrupts off, and
/// `domain` is what its requests pass through, coherently.
pub unsafe fn attach<Q: BootIo>(
    io: Q,
    domain: Arc<dyn DmaDomain>,
    inputs: Inputs,
) -> Result<(Wifi<Radio<Q>>, Found), AttachError> {
    let alpha2 = inputs.network.country.unwrap_or(*b"00");
    let country = inputs
        .database
        .select(alpha2)
        .map_err(|error| AttachError::Country(alpha2, error))?;
    let hardware = format!("pci:8086:{:04x}", inputs.device);
    let resource = inputs
        .firmware
        .load(requirement(&hardware))
        .map_err(|error| AttachError::Resource(error.kind))?;
    let firmware = Firmware::parse(resource.bytes()).map_err(AttachError::Firmware)?;
    firmware
        .require_api(FIRMWARE_API)
        .map_err(AttachError::Firmware)?;
    let (mut radio, found) = Radio::bring_up(io, inputs.pages, &domain, inputs.clock, &firmware)
        .map_err(AttachError::BringUp)?;
    radio.keep(resource.bytes());
    let address = found.factory.address;
    let station =
        Rtl8822c::new(radio, address, country, inputs.clock).map_err(AttachError::Station)?;
    Ok((station.keep(inputs.network, inputs.entropy), found))
}
