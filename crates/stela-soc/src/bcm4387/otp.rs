//! The chip's user OTP: the module identity macOS selects its firmware and
//! NVRAM files by.
//!
//! `kBCOM4387ChipUserOTP` places the user region at 0x13c for 0x2e0 bytes
//! (26B123, 0xfffffe000736f9f4); Linux brcmfmac reads the same region at the
//! GCI core's offset 0x113c (`brcmf_pcie_read_otp`), its second page here.
//! The region is a list of tuples (type, length, bytes); the system vendor
//! tuple (type 0x15) holds the header 0x00000008, then a chip and a board
//! parameter string, the board's carrying `M=` module, `V=` vendor and `m=`
//! version (`brcmf_pcie_parse_otp_sys_vendor`).
//!
//! Apple's driver reads the same tuple (`parseVersion1Tuple`, 26B123
//! 0xfffffe0008f49758: two bytes, then up to four strings) and publishes
//! every `key=value` pair in it with the chip number `C` and the
//! DeviceTree's `module-instance` `P` (`publishHWIdentifiers`,
//! 0x...8f4707c). Those name the firmware, `C-4387__s-C2/hokkaido.trx` and
//! `P-hokkaido_M-TPHN_V-u__m-4.7.txt`; nothing but the OTP gives `s`. macOS
//! 27.2 has BCM4387 firmware for module TPHN on the platforms hokkaido,
//! madagascar, maldives, okinawa and snake alone (the system volume's
//! file list, IPSW 26B131): the Mac mini M2's own miyake is a BCM4388
//! module (WLMT, steppings B0 and C0), so `stela_loader::devices::
//! admit_native_wifi` names hokkaido, the M2 MacBook Air's.

/// The chip's stepping, as its firmware directory names revision 7.
pub const STEPPING: &str = "C2";
/// Module, vendor and version.
pub const MODULE: (&str, &str, &str) = ("TPHN", "u", "4.7");
/// The user region's backplane address and size.
pub const BASE: u32 = 0x1801_113c;
pub const BYTES: u32 = 0x2e0;

const SYS_VENDOR: u8 = 0x15;
const VENDOR_HEADER: u32 = 0x0000_0008;

/// The user region's bytes.
pub fn image() -> [u8; BYTES as usize] {
    let mut image = [0u8; BYTES as usize];
    let (module, vendor, version) = MODULE;
    let mut tuple = alloc::vec::Vec::new();
    tuple.extend_from_slice(&VENDOR_HEADER.to_le_bytes());
    for part in ["s=", STEPPING] {
        tuple.extend_from_slice(part.as_bytes());
    }
    tuple.push(0);
    for part in ["M=", module, " V=", vendor, " m=", version] {
        tuple.extend_from_slice(part.as_bytes());
    }
    tuple.push(0);
    image[0] = SYS_VENDOR;
    image[1] = tuple.len() as u8;
    image[2..2 + tuple.len()].copy_from_slice(&tuple);
    image
}

/// The word index into the region of a backplane address in it.
pub fn offset(address: u32) -> Option<u32> {
    let aligned = BASE & !3;
    (aligned..BASE + BYTES)
        .contains(&address)
        .then(|| address - aligned)
}

/// The 32-bit word at `offset` from the word-aligned start below [`BASE`].
pub fn word(offset: u32) -> u32 {
    let image = image();
    let lead = (BASE & 3) as usize;
    let mut bytes = [0u8; 4];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let at = (offset as usize + index).checked_sub(lead);
        *byte = at.and_then(|at| image.get(at).copied()).unwrap_or(0);
    }
    u32::from_le_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tuple parses as brcmfmac's `brcmf_pcie_parse_otp` does.
    #[test]
    fn the_sys_vendor_tuple_names_module_vendor_and_version() {
        let image = image();
        assert_eq!(image[0], SYS_VENDOR);
        let length = image[1] as usize;
        let tuple = &image[2..2 + length];
        assert_eq!(
            u32::from_le_bytes(tuple[..4].try_into().unwrap()),
            VENDOR_HEADER
        );
        let strings: alloc::vec::Vec<&[u8]> = tuple[4..].split(|&b| b == 0).collect();
        assert_eq!(strings[0], b"s=C2");
        assert_eq!(strings[1], b"M=TPHN V=u m=4.7");
        // Read back through the backplane words.
        let mut bytes = alloc::vec::Vec::new();
        for index in 0..BYTES / 4 + 1 {
            bytes.extend_from_slice(&word(index * 4).to_le_bytes());
        }
        assert_eq!(
            &bytes[(BASE & 3) as usize..][..4],
            &[SYS_VENDOR, length as u8, 8, 0]
        );
        assert_eq!(offset(BASE), Some(BASE & 3));
        assert_eq!(offset(BASE + BYTES), None);
    }
}
