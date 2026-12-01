//! Immutable AP/SEP handoff security observations; no SEP execution owner.
/// The SEP's effective production status and security mode. The SEP shares
/// the AP's fuses, so Stela's SEP reports what the boot chain set for the AP
/// (`/chosen` `effective-production-status-ap`, `effective-security-mode-ap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityMode {
    pub production: bool,
    pub secure: bool,
}

/// The OS the AP booted, as BootPolicy's current OS type names it (26B123
/// libbootpolicy `_bootpolicy_os_type_to_string` table 0x1e1774c28: 0
/// macOS, 1 one true recoveryOS, 2 ordinary recoveryOS, 3 kcOS, 4
/// restoreOS, 5 postupgradeOS, 0xff unknown). A Mac's SEP learns it from
/// the boot chain; Stela's reads what iBoot wrote for the AP, `/chosen`
/// `osenvironment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CurrentOs {
    MacOs = 0,
    /// recoveryOS without the physical presence of a one true recoveryOS
    /// boot, which Stela has no way to enter.
    OrdinaryRecoveryOs = 2,
    KcOs = 3,
    RestoreOs = 4,
}

impl CurrentOs {
    /// The type of the `/chosen` `osenvironment` value `property`, NUL
    /// padded: empty is macOS, iBoot's `recoveryos`, `kcgen` and
    /// `darwinos-ramdisk` the recoveryOS, kcOS and restoreOS. Any other
    /// environment's type is not recovered.
    pub fn from_osenvironment(property: &[u8]) -> Option<Self> {
        let end = property
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(property.len());
        if property[end..].iter().any(|&byte| byte != 0) {
            return None;
        }
        match &property[..end] {
            b"" => Some(Self::MacOs),
            b"recoveryos" => Some(Self::OrdinaryRecoveryOs),
            b"kcgen" => Some(Self::KcOs),
            b"darwinos-ramdisk" => Some(Self::RestoreOs),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_current_os_is_the_osenvironment_iboot_wrote() {
        let padded = |name: &[u8]| {
            let mut bytes = [0; 32];
            bytes[..name.len()].copy_from_slice(name);
            bytes
        };
        assert_eq!(
            CurrentOs::from_osenvironment(&[0; 32]),
            Some(CurrentOs::MacOs)
        );
        assert_eq!(CurrentOs::from_osenvironment(&[]), Some(CurrentOs::MacOs));
        assert_eq!(
            CurrentOs::from_osenvironment(&padded(b"recoveryos")),
            Some(CurrentOs::OrdinaryRecoveryOs)
        );
        assert_eq!(
            CurrentOs::from_osenvironment(&padded(b"kcgen")),
            Some(CurrentOs::KcOs)
        );
        assert_eq!(
            CurrentOs::from_osenvironment(b"darwinos-ramdisk\0"),
            Some(CurrentOs::RestoreOs)
        );
        for unrecovered in [
            &padded(b"upgrade")[..],
            &padded(b"diagnostics"),
            &padded(b"recovery"),
            b"recoveryos\0x",
        ] {
            assert_eq!(CurrentOs::from_osenvironment(unrecovered), None);
        }
    }
}
