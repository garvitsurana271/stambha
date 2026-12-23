// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2015 Intel Corporation
//! Legacy identity/naming adapted from pinned Linux btintel.c/btintel.h.
use super::{Error, Result};
use crate::{firmware::Target, usb::xhci::Device};
use alloc::{format, string::String};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub usb_vendor: u16,
    pub usb_product: u16,
    pub usb_revision: u16,
    pub hardware_variant: u8,
    pub hardware_revision: u8,
    pub firmware_variant: u8,
    pub firmware_revision: u8,
    pub firmware_patch: u8,
    /// Build number, calendar week and year since 2000.
    pub build: [u8; 3],
}
impl Identity {
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    pub(crate) fn usb(device: &Device) -> Result<(u16, u16, u16)> {
        let d = &device.descriptor;
        let vendor = u16::from_le_bytes([d[8], d[9]]);
        let product = u16::from_le_bytes([d[10], d[11]]);
        if !Self::listed(vendor, product) && !Self::rom_listed(vendor, product) {
            return Err(Error::Unsupported("Intel combined USB identity"));
        }
        Ok((vendor, product, u16::from_le_bytes([d[12], d[13]])))
    }
    /// Exact pinned combined USB IDs; HCI identity and platform requirements
    /// independently decide which initialization path is supported.
    pub(crate) fn listed(vendor: u16, product: u16) -> bool {
        vendor == 0x8087
            && matches!(
                product,
                0x0a2b
                    | 0x0aaa
                    | 0x0025
                    | 0x0026
                    | 0x0029
                    | 0x0032
                    | 0x0033
                    | 0x0035
                    | 0x0036
                    | 0x0037
                    | 0x0038
                    | 0x0039
                    | 0x0040
            )
    }
    /// The legacy ROM controllers `super::rom` knows: Stone Peak's one ID,
    /// which the Wireless 3165 and 7265 share. The other IDs Linux patches
    /// this way (8087:07dc, 8087:0aa7) are not here: no owner has tried one.
    pub(crate) fn rom_listed(vendor: u16, product: u16) -> bool {
        (vendor, product) == (0x8087, 0x0a2a)
    }
    #[cfg(test)]
    #[expect(
        clippy::result_large_err,
        reason = "This test-only return keeps the shared typed source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn parse(device: &Device, p: &[u8]) -> Result<Self> {
        let (usb_vendor, usb_product, usb_revision) = Self::usb(device)?;
        Self::parse_usb((usb_vendor, usb_product, usb_revision), p)
    }
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn parse_usb(
        (usb_vendor, usb_product, usb_revision): (u16, u16, u16),
        p: &[u8],
    ) -> Result<Self> {
        if p.len() != 10 || p[0] != 0 || p[1] != 0x37 {
            return Err(Error::Unsupported("legacy Intel version required"));
        }
        if !matches!(p[2], 0x0b | 0x0c | 0x11..=0x14) || !matches!(p[4], 0x06 | 0x23) {
            return Err(Error::Unsupported("Intel hardware/firmware variant"));
        }
        Ok(Self {
            usb_vendor,
            usb_product,
            usb_revision,
            hardware_variant: p[2],
            hardware_revision: p[3],
            firmware_variant: p[4],
            firmware_revision: p[5],
            firmware_patch: p[9],
            build: [p[6], p[7], p[8]],
        })
    }
    /// Read Version's answer from a legacy ROM: Linux
    /// `btintel_setup_combined` takes platform 0x37 and variant 0x08 to ROM
    /// patching, whatever the ROM's own version.
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn parse_rom(
        (usb_vendor, usb_product, usb_revision): (u16, u16, u16),
        p: &[u8],
    ) -> Result<Self> {
        let &[
            0,
            platform,
            hardware_variant,
            hardware_revision,
            firmware_variant,
            firmware_revision,
            number,
            week,
            year,
            firmware_patch,
        ] = p
        else {
            return Err(Error::Protocol("legacy ROM version length"));
        };
        let identity = Self {
            usb_vendor,
            usb_product,
            usb_revision,
            hardware_variant,
            hardware_revision,
            firmware_variant,
            firmware_revision,
            firmware_patch,
            build: [number, week, year],
        };
        if platform != 0x37 || !identity.is_rom() {
            return Err(Error::UnsupportedRom(RomVersion {
                platform,
                ..identity.rom_version()
            }));
        }
        Ok(identity)
    }
    /// Whether this is a legacy ROM (Stone Peak), with no boot loader.
    pub(super) fn is_rom(&self) -> bool {
        self.hardware_variant == 0x08
    }
    pub(super) fn rom_version(&self) -> RomVersion {
        RomVersion {
            platform: 0x37,
            hardware: [self.hardware_variant, self.hardware_revision],
            firmware: [self.firmware_variant, self.firmware_revision],
            build: self.build,
            patch: self.firmware_patch,
        }
    }
    /// The patch file of this exact ROM, as `btintel_legacy_rom_get_fw`
    /// names it.
    pub(super) fn rom_filename(&self) -> String {
        format!(
            "intel/ibt-hw-37.{:x}.{:x}-fw-{:x}.{:x}.{:x}.{:x}.{:x}.bseq",
            self.hardware_variant,
            self.hardware_revision,
            self.firmware_variant,
            self.firmware_revision,
            self.build[0],
            self.build[1],
            self.build[2]
        )
    }
    /// The variant's default file, tried when the ROM's own is missing.
    pub(super) fn rom_default_filename(&self) -> String {
        format!("intel/ibt-hw-37.{:x}.bseq", self.hardware_variant)
    }
    /// Every version byte, as the firmware request names the ROM.
    pub(super) fn rom_revision_label(&self) -> String {
        format!(
            "37:{:02x}:{:02x}:fw-{:02x}-{:02x}-{:02x}-{:02x}-{:02x}",
            self.hardware_variant,
            self.hardware_revision,
            self.firmware_variant,
            self.firmware_revision,
            self.build[0],
            self.build[1],
            self.build[2]
        )
    }
    pub fn hardware_label(&self) -> String {
        format!(
            "usb:{:04x}:{:04x}:{:04x}",
            self.usb_vendor, self.usb_product, self.usb_revision
        )
    }
    pub fn revision_label(&self, boot: &BootParameters) -> String {
        format!(
            "37:{:02x}:{:02x}:{:02x}:dev-{:04x}:otp-{:02x}-{:02x}-{:02x}:key-{:02x}-{:02x}:locks-{:02x}-{:02x}-{:02x}:min-{:02x}-{:02x}-{:02x}:loader-{:02x}-{:02x}-{:02x}-{:02x}:unlock-{:02x}",
            self.hardware_variant,
            self.hardware_revision,
            self.firmware_revision,
            boot.device_revision,
            boot.raw[1],
            boot.raw[2],
            boot.raw[3],
            boot.raw[7],
            boot.raw[8],
            boot.raw[9],
            boot.raw[10],
            boot.raw[11],
            boot.raw[18],
            boot.raw[19],
            boot.raw[20],
            self.build[0],
            self.build[1],
            self.build[2],
            self.firmware_patch,
            boot.raw[22]
        )
    }
    pub fn filename(&self, boot: &BootParameters, suffix: &str) -> String {
        if matches!(self.hardware_variant, 0x0b | 0x0c) {
            format!(
                "intel/ibt-{}-{}.{}",
                self.hardware_variant, boot.device_revision, suffix
            )
        } else {
            format!(
                "intel/ibt-{}-{}-{}.{}",
                self.hardware_variant, self.hardware_revision, self.firmware_revision, suffix
            )
        }
    }
    pub fn target<'a>(&self, hardware: &'a str, revision: &'a str) -> Target<'a> {
        Target {
            driver: "intel-bluetooth-usb-rsa",
            hardware,
            revision,
            board: None,
        }
    }
    pub(super) fn same_hardware(&self, other: &Self) -> bool {
        (
            self.usb_vendor,
            self.usb_product,
            self.usb_revision,
            self.hardware_variant,
            self.hardware_revision,
        ) == (
            other.usb_vendor,
            other.usb_product,
            other.usb_revision,
            other.hardware_variant,
            other.hardware_revision,
        )
    }
}

/// A legacy ROM's version bytes, printed in hexadecimal as Linux names its
/// files: they say which chip and ROM this is and nothing of its owner, so
/// the log keeps them whole.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RomVersion {
    pub platform: u8,
    /// Variant and revision.
    pub hardware: [u8; 2],
    /// Variant and revision.
    pub firmware: [u8; 2],
    /// Build number, calendar week and year since 2000.
    pub build: [u8; 3],
    pub patch: u8,
}
impl core::fmt::Debug for RomVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "hw {:x}.{:x}.{:x} fw {:x}.{:x}.{:x}.{:x}.{:x} patch {:02x}",
            self.platform,
            self.hardware[0],
            self.hardware[1],
            self.firmware[0],
            self.firmware[1],
            self.build[0],
            self.build[1],
            self.build[2],
            self.patch
        )
    }
}

#[derive(Clone)]
pub struct BootParameters {
    pub device_revision: u16,
    pub minimum_build: [u8; 3],
    pub address: [u8; 6],
    raw: [u8; 23],
}
/// The parameters print the controller's address as its vendor half and
/// last byte, and the raw read, which holds it, as its length
/// (`crate::bluetooth::redacted`).
impl core::fmt::Debug for BootParameters {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use crate::bluetooth::redacted::{Address, Bytes};
        f.debug_struct("BootParameters")
            .field("device_revision", &self.device_revision)
            .field("minimum_build", &self.minimum_build)
            .field("address", &Address(&self.address))
            .field("raw", &Bytes(&self.raw))
            .finish()
    }
}
impl BootParameters {
    #[expect(
        clippy::result_large_err,
        reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
    )]
    pub(super) fn parse(p: &[u8]) -> Result<Self> {
        let raw: [u8; 23] = p
            .try_into()
            .map_err(|_| Error::Protocol("Intel boot parameter length"))?;
        if raw[0] != 0 || raw[6] != 1 || raw[21] != 0 {
            return Err(Error::Unsupported(
                "secure boot and per-fragment command completions required",
            ));
        }
        let address: [u8; 6] = raw[12..18].try_into().unwrap();
        valid_address(address)?;
        Ok(Self {
            device_revision: u16::from_le_bytes([raw[4], raw[5]]),
            minimum_build: [raw[18], raw[19], raw[20]],
            address,
            raw,
        })
    }
}
#[expect(
    clippy::result_large_err,
    reason = "The shared error preserves exact source and cleanup causes without allocating on propagation."
)]
pub(super) fn valid_address(address: [u8; 6]) -> Result<()> {
    if address == [0; 6] || address == [0xff; 6] || address == [0, 0x8b, 0x9e, 0x19, 0x03, 0] {
        return Err(Error::Protocol("invalid/default Intel Bluetooth address"));
    }
    Ok(())
}
pub(super) fn build_key(build: [u8; 3]) -> (u8, u8, u8) {
    (build[2], build[1], build[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn firmware_selection_keeps_exact_usb_silicon_and_boot_loader_identity() {
        let (device, _, _) = super::super::tests::fixture();
        let mut version = [0, 0x37, 0x14, 1, 6, 3, 1, 30, 26, 0];
        let identity = Identity::parse(&device, &version).unwrap();
        let mut bytes = [0; 23];
        bytes[4] = 5;
        bytes[6] = 1;
        bytes[12..18].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        let boot = BootParameters::parse(&bytes).unwrap();
        assert_eq!(identity.filename(&boot, "sfi"), "intel/ibt-20-1-3.sfi");
        for variant in [0x0b, 0x0c] {
            version[2] = variant;
            let id = Identity::parse(&device, &version).unwrap();
            assert_eq!(
                id.filename(&boot, "ddc"),
                format!("intel/ibt-{variant}-5.ddc")
            );
        }
        let original = identity.revision_label(&boot);
        for at in [1, 2, 3, 4, 5, 7, 8, 9, 10, 11, 18, 19, 20, 22] {
            let mut changed = bytes;
            changed[at] ^= 1;
            assert_ne!(
                identity.revision_label(&BootParameters::parse(&changed).unwrap()),
                original,
                "boot field {at}"
            );
        }
        for at in [0, 6, 21] {
            let mut changed = bytes;
            changed[at] ^= 1;
            assert!(BootParameters::parse(&changed).is_err());
        }
        version[2] = 0x17;
        assert!(Identity::parse(&device, &version).is_err());
        let mut unknown = device;
        unknown.descriptor[10] = 0xff;
        assert!(Identity::usb(&unknown).is_err());
    }

    /// The boot parameters hold the controller's own address: printed, it
    /// keeps its vendor half and last byte, and the raw read its length.
    #[test]
    fn boot_parameters_print_no_address_middle_or_raw_byte() {
        let mut bytes = [0; 23];
        bytes[6] = 1;
        // 32:31:30:b8:a7:10, a synthetic address, in HCI order.
        bytes[12..18].copy_from_slice(&[0x10, 0xa7, 0xb8, 0x30, 0x31, 0x32]);
        let boot = BootParameters::parse(&bytes).unwrap();
        let text = format!("{boot:?}");
        assert!(text.contains("address: 32:31:30:..:..:10"), "{text}");
        assert!(text.contains("raw: <23 bytes>"), "{text}");
        for secret in ["167", "184", "a7", "b8"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}
