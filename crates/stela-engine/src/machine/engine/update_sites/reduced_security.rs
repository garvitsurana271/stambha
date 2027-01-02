//! `--guest-reduced-security`: a software update sees the Reduced Security a
//! Stambha boot is.
//!
//! Stambha starts what the Preboot volume holds without a LocalPolicy the SEP
//! verified, as a Mac at Reduced Security may and one at Full Security does
//! not. The update brain asks BootPolicy for the volume's security mode
//! (`_wrap_bootpolicy_get_security_mode`), and when BootPolicy cannot answer,
//! as for an install without a LocalPolicy, "assumes full for the moment"
//! (mode 1). Full security makes the apply check every boot object's AP nonce
//! against the device's (`_prepare_boot_environment`). After an update that
//! committed its firmware but did not finish, the next prepare stages that
//! firmware again, bound to the earlier attempt's nonce, and its apply fails
//! with MSU_ERR_BOOT_SETUP_FAILURE. A Mac at Reduced Security (mode 2) skips
//! the check.
//!
//! With this option a reported mode 1 becomes 2 in the caller's variable.
//!
//! Where the variable is comes from the caller's shape: `add x0, sp, #imm`
//! just before a `bl` that called the wrapper itself, so it lies at `sp +
//! imm`. A caller that reached the wrapper by another function's tail call,
//! or set `x0` otherwise, is not recognized: the mode stays as reported.
use super::code::{Ending, Fields};
use super::log::Kind;
use super::{Before, *};

/// BootPolicy's full security mode.
const FULL: u32 = 1;
/// BootPolicy's reduced ("medium") security mode.
const REDUCED: u32 = 2;

/// One build's `_wrap_bootpolicy_get_security_mode`, from its fallback's
/// store of mode 1 through its `retab`.
pub(super) struct Site {
    pub(super) build: &'static str,
    pub(super) ending: Ending,
}

pub(super) const SITES: &[Site] = &[
    // The brain's function is at 0x24a7c4, its `retab` at 0x24a87c. Its
    // callers are `_create_update_context_with_error` (0x5f450) and
    // `_MSUPrepareSplatRollback_server` (0x5cc9c).
    Site {
        build: "MacUpdateBrain 26B131",
        ending: Ending::new(
            36,
            Fields::Placed,
            0x81da_5252_4636_4d0d,
            b"6392edf5264a4aa53e529b2c39106168bbf5c161e2e7d10321661606aba1823b",
        ),
    },
];

/// The immediate of `add x0, sp, #imm` (or `mov x0, sp`): a caller's pointer
/// to a variable of its frame.
pub(super) fn x0_from_sp(word: u32) -> Option<u64> {
    // sf=1, op=0, S=0, 100010, sh, imm12, Rn=31 (sp), Rd=0.
    (word & 0xff80_03ff == 0x9100_03e0).then(|| {
        let immediate = u64::from((word >> 10) & 0xfff);
        match word & (1 << 22) != 0 {
            true => immediate << 12,
            false => immediate,
        }
    })
}

/// The site `before` ends in.
pub(super) fn site(sites: &'static [Site], before: &Before) -> Option<usize> {
    sites.iter().position(|site| before.is(&site.ending))
}

impl<H: Host, D: Devices> Machine<H, D> {
    /// At the `retab` of site `index`, returning success: a reported full
    /// security mode is reduced. The return then completes as usual.
    pub(super) fn reduced_security_site(&mut self, index: usize) {
        if self.cpu.state.x[0] as u32 != 0 {
            return;
        }
        let retab = self.cpu.pc;
        let returns = self.strip_instruction_pointer(self.cpu.state.x[30]);
        let distance = returns.wrapping_sub(retab);
        let address = match self.mode_variable(returns, retab) {
            Some(Some(address)) => address,
            Some(None) => {
                self.note_update_site(Kind::ReducedSecurityCaller(index), distance);
                return;
            }
            None => {
                self.note_update_site(Kind::ReducedSecurityUnread(index), distance);
                return;
            }
        };
        let kind = match self.guest_word(address) {
            Some(FULL) if self.write_virtual(address, &REDUCED.to_le_bytes()) => {
                Kind::ReducedSecurity(index)
            }
            Some(FULL) | None => Kind::ReducedSecurityKept(index),
            Some(_) => return,
        };
        self.note_update_site(kind, 0);
    }

    /// The mode variable of the wrapper's caller, which the `retab` at
    /// `retab` returns to at `returns`: none for a caller of another shape,
    /// and `None` when its code cannot be read.
    fn mode_variable(&mut self, returns: u64, retab: u64) -> Option<Option<u64>> {
        let Some(pointer) = returns.checked_sub(2 * INSTRUCTION) else {
            return Some(None);
        };
        let Some(offset) = x0_from_sp(self.guest_word(pointer)?) else {
            return Some(None);
        };
        let calls = self.guest_calls_function_of(returns, retab)?;
        Some(calls.then(|| self.cpu.state.sp.wrapping_add(offset)))
    }

    /// Write `bytes` to RAM at `address` in the current regime, as a store
    /// there would: a write that does not translate, may not be made or
    /// reaches no RAM is `false`, and nothing is faulted. The bytes must lie
    /// in one fetch page.
    pub(super) fn write_virtual(&mut self, address: u64, bytes: &[u8]) -> bool {
        let last = address.wrapping_add(bytes.len() as u64).wrapping_sub(1);
        if bytes.is_empty() || address & !(FETCH_PAGE - 1) != last & !(FETCH_PAGE - 1) {
            return false;
        }
        self.aged(address, Access::Write)
            .is_some_and(|physical| self.host.write_ram(physical, bytes))
    }
}
