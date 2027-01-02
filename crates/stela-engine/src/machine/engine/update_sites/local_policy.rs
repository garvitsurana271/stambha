//! `--guest-local-policy-trust`: macOS decodes the LocalPolicies this
//! machine's SEP signs.
//!
//! libbootpolicy decodes a LocalPolicy file in user space
//! (`_image4_decode_local_policy`) and checks it against Apple's LocalPolicy
//! certificate chains. A Mac's SEP signs with a key Apple certified; the
//! modelled SEP signs with its own and has no certificate for it, so an
//! update's finalize, which decodes the policies it just had the SEP sign,
//! fails with "corrupt policy".
//!
//! `__Img4DecodePerformTrustEvaluationWithCallbacksInternal` calls a chain's
//! callbacks with `blraaz x8`, the chain in `x23`: +0x08 evaluates the
//! certificates, +0x10 checks the signature with the leaf's key and +0x18
//! evaluates the leaf's properties. With this option, at those three calls,
//! and only when the chain in `x23` is one of a known build's LocalPolicy
//! chains, the callback answers 0, success, without being called. Two things
//! tell such a chain: it is byte for byte the one where the build has it, and
//! its first callback is the function that evaluates the certificates of that
//! chain alone. The second holds in a build whose chains moved. Everything
//! else of the decode, the manifest's digest and properties among it, runs as
//! Apple's, and so does every other chain.
//!
//! This makes macOS take a LocalPolicy at its word; it does not make the boot
//! do so.
use super::code::{Ending, Fields};
use super::log::Kind;
use super::{Before, *};

/// An Img4 decode chain's size.
pub(super) const CHAIN_BYTES: usize = 0x38;

/// One callback's call: the code that ends in its `blraaz x8`, the same in
/// every build known.
pub(super) struct Callback {
    pub(super) name: &'static str,
    pub(super) ending: Ending,
}

/// The calls, in the order of [`Build::calls`].
pub(super) const CALLBACKS: &[Callback] = &[
    Callback {
        name: "certificate chain",
        ending: Ending::new(
            36,
            Fields::Exact,
            0xd3ab_510e_2d31_e658,
            b"967598fead6555e58ef4f1d4496d1f58ae8ef71cd9e65ad98a5f163250a17c02",
        ),
    },
    Callback {
        name: "signature",
        ending: Ending::new(
            36,
            Fields::Exact,
            0x51b5_8824_b0fd_4421,
            b"70a29fee3a84e8fb32eefce1f7a09bc738038b0dd722ba019dec6b4533a3cf5d",
        ),
    },
    Callback {
        name: "leaf properties",
        ending: Ending::new(
            28,
            Fields::Exact,
            0x484f_d977_4b42_53f7,
            b"eec4a161020ef0bb620fc3c7c56d6db0391752b3927d44a9086b14b7de715376",
        ),
    },
];

/// Where a build's shared cache has the calls and its first LocalPolicy
/// chain, unslid: the cache slides as one unit, so their distance stays.
pub(super) struct Build {
    pub(super) name: &'static str,
    /// The `blraaz x8` of each of [`CALLBACKS`].
    pub(super) calls: [u64; 3],
    /// `_kImg4DecodeLocalPolicyEc384Sha384`, with its `…Hacktivate` and `…QA`
    /// right after it.
    pub(super) chains: u64,
}

/// How far before the first call each chain's own function lies that
/// evaluates its certificates, in the order of the chains: one library's text,
/// the same in 26B131, 26C62 and 26C91. No other chain has one of them.
const CERTIFICATES: [u64; 3] = [0x1_6680, 0x1_6618, 0x1_65e8];

pub(super) const BUILDS: &[Build] = &[
    Build {
        name: "26B123",
        calls: [0x1_b7ec_8e5c, 0x1_b7ec_8eac, 0x1_b7ec_8f20],
        chains: 0x1_e66a_cfb8,
    },
    Build {
        name: "26B131",
        calls: [0x1_b7ec_8e5c, 0x1_b7ec_8eac, 0x1_b7ec_8f20],
        chains: 0x1_e66a_d018,
    },
    // 26C91, too: its distances are the same.
    Build {
        name: "26C62",
        calls: [0x1_b7c0_fe5c, 0x1_b7c0_feac, 0x1_b7c0_ff20],
        chains: 0x1_e65b_0c70,
    },
];

/// The calls and the builds the engine knows.
#[derive(Clone, Copy)]
pub(super) struct Known {
    pub(super) callbacks: &'static [Callback],
    pub(super) builds: &'static [Build],
    pub(super) certificates: [u64; 3],
}

pub(super) const KNOWN: Known = Known {
    callbacks: CALLBACKS,
    builds: BUILDS,
    certificates: CERTIFICATES,
};

/// The callback the code in `before` calls.
pub(super) fn site(known: Known, before: &Before) -> Option<usize> {
    known
        .callbacks
        .iter()
        .position(|callback| before.is(&callback.ending))
}

impl<H: Host, D: Devices> Machine<H, D> {
    /// At the call of callback `index`: when the chain is a LocalPolicy one,
    /// return 0 to after the call as the callback would, else let the call
    /// complete.
    pub(super) fn local_policy_site(&mut self, index: usize) -> Option<Step> {
        let mut chain = [0; CHAIN_BYTES];
        if !self.read_guest(self.cpu.state.x[23], &mut chain) {
            return None;
        }
        let Some(build) = self.local_policy_build(index, &chain) else {
            self.note_update_site(Kind::OtherChain(index), 0);
            return None;
        };
        self.note_update_site(Kind::LocalPolicy(index, build), 0);
        self.cpu.state.x[0] = 0;
        self.cpu.state.x[30] = self.cpu.pc.wrapping_add(INSTRUCTION);
        Some(self.next())
    }

    /// The build that has `chain` among its LocalPolicy chains, at their
    /// distance from callback `index`'s call at the PC, and with that chain's
    /// own certificate function.
    fn local_policy_build(&mut self, index: usize, chain: &[u8; CHAIN_BYTES]) -> Option<usize> {
        let pc = self.cpu.pc;
        let first = u64::from_le_bytes(*chain[8..].first_chunk().expect("a chain's bytes"));
        let first = self.strip_instruction_pointer(first);
        let Known {
            builds,
            certificates,
            ..
        } = self.update_sites.tables.local_policy;
        builds.iter().position(|build| {
            let slid = pc.wrapping_sub(build.calls[index]);
            (0..).zip(certificates).any(|(at, before)| {
                let address = build.chains.wrapping_add(at * CHAIN_BYTES as u64);
                let mut known = [0; CHAIN_BYTES];
                first == build.calls[0].wrapping_sub(before).wrapping_add(slid)
                    && self.read_guest(address.wrapping_add(slid), &mut known)
                    && known == *chain
            })
        })
    }
}
