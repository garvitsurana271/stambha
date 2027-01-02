//! `--guest-eapfs`: a software update commits its Cryptex1 in its own
//! ramdisk, as on a Mac whose Data volume supports eAPFS.
//!
//! An update that requires eAPFS (`EAPFSEnabled` in its attributes) asks
//! whether the target Data volume supports it (`_volume_supports_eapfs` of
//! the update brain: `fsctl(mountPoint, 0x40184a16)`, bit 3 of byte 8). On a
//! no, `_latch_postupgrade_boot_if_needed` latches a post-upgrade boot, and
//! patchd leaves the swap of `cryptex1/proposed` into `cryptex1/current` to
//! that boot. Here the answer is no, and the post-upgrade boot runs an
//! unmount, a dry run of the APFS migrator and a bless, but not the swap: the
//! next boot of the updated system refuses its old Cryptex1.
//!
//! With this option the check answers yes when it returns to the latch: no
//! post-upgrade boot is latched, and patchd swaps the Cryptex1 in the
//! ramdisk.
//!
//! The latch is known by its shape, so that another build's is too: the
//! return is to a `tbnz w0, #0` on the answer, just after a `bl` that called
//! the check itself. Any caller of that shape gets the answer yes; the latch
//! is the check's only caller, and any other would ask the same question of
//! the same volume.
use super::code::{Ending, Fields};
use super::log::Kind;
use super::{Before, *};

/// One build's `_volume_supports_eapfs`, from its `cbz w0` after the `fsctl`
/// through its `retab`.
pub(super) struct Site {
    pub(super) build: &'static str,
    pub(super) ending: Ending,
}

pub(super) const SITES: &[Site] = &[
    // The brain's function is at 0x2be40, its `retab` at 0x2be8c; the latch
    // (0x61d78) calls it at 0x61dc4. Nothing in it is placed by the linker.
    Site {
        build: "MacUpdateBrain 26B131",
        ending: Ending::new(
            32,
            Fields::Placed,
            0x30fd_1a2b_7c23_a21b,
            b"b5d8aa6b24789868a0d53381881b9a83e5a890eda26efad55dbf6c7d28b8e37c",
        ),
    },
];

/// Whether `word` is `tbnz w0, #0, …`: a caller testing a boolean result.
pub(super) fn tests_result_bit(word: u32) -> bool {
    // b5=0, 011011, op=1 (tbnz), b40=0, imm14, Rt=0.
    word & 0xfff8_001f == 0x3700_0000
}

/// The site `before` ends in.
pub(super) fn site(sites: &'static [Site], before: &Before) -> Option<usize> {
    sites.iter().position(|site| before.is(&site.ending))
}

impl<H: Host, D: Devices> Machine<H, D> {
    /// At the `retab` of site `index`: the Data volume supports eAPFS, when
    /// the return is to the latch. The return then completes as usual.
    pub(super) fn eapfs_site(&mut self, index: usize) {
        if self.cpu.state.x[0] & 1 != 0 {
            return;
        }
        let retab = self.cpu.pc;
        let returns = self.strip_instruction_pointer(self.cpu.state.x[30]);
        let latch = match self.guest_word(returns) {
            Some(word) if tests_result_bit(word) => self.guest_calls_function_of(returns, retab),
            Some(_) => Some(false),
            None => None,
        };
        match latch {
            Some(true) => {
                self.cpu.state.x[0] = 1;
                self.note_update_site(Kind::Eapfs(index), 0);
            }
            Some(false) => {
                self.note_update_site(Kind::EapfsCaller(index), returns.wrapping_sub(retab));
            }
            None => self.note_update_site(Kind::EapfsUnread(index), returns.wrapping_sub(retab)),
        }
    }
}
