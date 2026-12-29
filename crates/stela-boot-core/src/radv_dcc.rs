//! `--radv-dcc` (`options::RADV_DCC`): whether RADV keeps color compression
//! (DCC), which `compat/libc/libc.c` turns off for every AMD GPU.
//!
//! It is off because an RX 6800 XT (GFX10.3) sampled an image a copy had
//! filled as blank: up to GFX11.7 compression follows an image's layout, and
//! Stela's Metal device keeps every image in the general one. On GFX12 the
//! allocation decides it, whatever an image's layout: RADV asks for
//! `RADEON_FLAG_GFX12_ALLOW_DCC` on device memory the CPU cannot reach
//! (Mesa 26.2.5, `src/amd/vulkan/radv_device_memory.c:249`), from amdgpu's
//! DRM minor 60 on (`src/amd/common/ac_gpu_info.c:1163`), and its winsys
//! turns that into the kernel's `AMDGPU_GEM_CREATE_GFX12_DCC`
//! (`src/amd/vulkan/winsys/amdgpu/radv_amdgpu_bo.c:628`).
//! `RADV_DEBUG=nodcc` withholds that flag, and marks each image's surface
//! `RADEON_SURF_DISABLE_DCC` to match (`src/amd/vulkan/radv_image.c:572`).
//! So the option is honored on that generation alone.
//!
//! RADV reads the variable as an instance is made, for every AMD GPU of it,
//! and makes another when a lost device reopens. So one AMD GPU of another
//! generation keeps compression off for all, and for the rest of the boot.
//!
//! Asking a GPU's family opens and closes a file of it, and amdgpu's close
//! waits, unbounded, on a GPU it is still resetting. So [`Choice::decide`]
//! asks each GPU once, before any AMD GPU's service gives it work, and never
//! one whose file was kept open because its first submission hung it.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// `AMDGPU_FAMILY_GC_12_0_0` (`amdgpu_drm.h`), the family amdgpu's device
/// query gives graphics 12.0.0 and 12.0.1: Navi 44 and Navi 48.
pub const FAMILY_GC_12_0_0: u32 = 152;

/// What the option came to as an AMD GPU opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Not asked for.
    Off,
    /// Asked for, and every AMD GPU of this PC is GFX12.
    On,
    /// Asked for on a PC with an AMD GPU of another generation, one that did
    /// not name its own, or one whose Metal service was given up with its
    /// file open.
    Refused,
}

impl Decision {
    /// The boot log's line of it.
    pub const fn line(self) -> &'static str {
        match self {
            Self::Off => {
                "GPU RADV DCC off: RADV runs with RADV_DEBUG=nodcc; --radv-dcc on the startup \
                 choice's line keeps color compression on where every AMD GPU is GFX12"
            }
            Self::On => "GPU RADV DCC on (--radv-dcc): RADV keeps GFX12's color compression",
            Self::Refused => {
                "GPU RADV DCC off: --radv-dcc is honored only where every AMD GPU is GFX12 \
                 and working, and one here is not or did not name its family; RADV runs with \
                 RADV_DEBUG=nodcc"
            }
        }
    }
}

/// The boot's choice, which RADV's `getenv` reads.
#[derive(Default)]
pub struct Choice {
    asked: AtomicBool,
    refused: AtomicBool,
    on: AtomicBool,
    /// The bound GPUs, one bit each by index, that named GFX12.
    gfx12: AtomicU64,
}

impl Choice {
    pub const fn new() -> Self {
        Self {
            asked: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            on: AtomicBool::new(false),
            gfx12: AtomicU64::new(0),
        }
    }

    /// Takes what the options ask, before a GPU opens.
    pub fn ask(&self, asked: bool) {
        self.asked.store(asked, Ordering::Relaxed);
    }

    /// Decides before the Vulkan instance of the AMD GPU `opening` is made:
    /// its bound index and the family its kernel driver just named. `amd` is
    /// every AMD GPU bound so far, by index. `query` asks another one's
    /// family (`None` where it does not answer), only when the option is
    /// asked for and once per GPU, and never one that `kept` says holds a
    /// file open: that one refuses the option, as what hung it may be the
    /// compression.
    pub fn decide(
        &self,
        opening: (usize, u32),
        amd: impl IntoIterator<Item = usize>,
        kept: impl Fn(usize) -> bool,
        mut query: impl FnMut(usize) -> Option<u32>,
    ) -> Decision {
        if !self.asked.load(Ordering::Relaxed) {
            return Decision::Off;
        }
        let mut gfx12 = |index: usize| {
            if index >= 64 || kept(index) {
                return false;
            }
            let bit = 1 << index;
            if self.gfx12.load(Ordering::Relaxed) & bit != 0 {
                return true;
            }
            let family = if index == opening.0 {
                Some(opening.1)
            } else {
                query(index)
            };
            let named = family == Some(FAMILY_GC_12_0_0);
            if named {
                self.gfx12.fetch_or(bit, Ordering::Relaxed);
            }
            named
        };
        // The first GPU to refuse ends it: none is asked after that.
        let on =
            !self.refused.load(Ordering::Relaxed) && gfx12(opening.0) && amd.into_iter().all(gfx12);
        self.refused.store(!on, Ordering::Relaxed);
        self.on.store(on, Ordering::Release);
        if on { Decision::On } else { Decision::Refused }
    }

    /// Whether RADV keeps DCC on in an instance made now.
    pub fn on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GFX12: Option<u32> = Some(FAMILY_GC_12_0_0);
    /// `AMDGPU_FAMILY_NV`, the RX 6800 XT's, and `AMDGPU_FAMILY_RV`, the
    /// Ryzen 5 5600G's graphics'.
    const OTHERS: [Option<u32>; 3] = [Some(143), Some(142), None];

    fn asked() -> Choice {
        let choice = Choice::new();
        choice.ask(true);
        choice
    }

    /// Opens the GPU at `index` of `families`, none of which hung.
    fn open(choice: &Choice, index: usize, families: &[Option<u32>]) -> Decision {
        choice.decide(
            (index, families[index].unwrap_or(0)),
            0..families.len(),
            |_| false,
            |other| {
                assert_ne!(other, index, "the opening GPU was queried already");
                families[other]
            },
        )
    }

    fn never(index: usize) -> Option<u32> {
        panic!("GPU {index} queried")
    }

    #[test]
    fn compression_stays_off_and_no_gpu_is_queried_unless_asked() {
        let choice = Choice::new();
        assert_eq!(
            choice.decide((0, FAMILY_GC_12_0_0), 0..2, |_| false, never),
            Decision::Off
        );
        assert!(!choice.on());
    }

    #[test]
    fn compression_is_on_only_where_every_amd_gpu_is_gfx12() {
        for families in [&[GFX12][..], &[GFX12, GFX12]] {
            for index in 0..families.len() {
                let choice = asked();
                assert!(!choice.on(), "before a GPU opens");
                assert_eq!(open(&choice, index, families), Decision::On);
                assert!(choice.on());
            }
        }
        for other in OTHERS {
            for families in [&[other][..], &[GFX12, other], &[other, GFX12]] {
                for index in 0..families.len() {
                    let choice = asked();
                    assert_eq!(open(&choice, index, families), Decision::Refused);
                    assert!(!choice.on(), "{families:?}");
                }
            }
        }
    }

    #[test]
    fn an_older_gpu_bound_later_ends_compression_for_the_boot() {
        let choice = asked();
        assert_eq!(open(&choice, 0, &[GFX12]), Decision::On);
        assert_eq!(open(&choice, 1, &[GFX12, Some(142)]), Decision::Refused);
        assert!(!choice.on());
        assert_eq!(open(&choice, 0, &[GFX12]), Decision::Refused);
        assert!(!choice.on());
    }

    #[test]
    fn a_gpu_whose_file_is_kept_is_never_queried_and_refuses_compression() {
        // It hung in its own first submission, after it was decided on.
        let choice = asked();
        assert_eq!(open(&choice, 0, &[GFX12, GFX12]), Decision::On);
        assert_eq!(
            choice.decide((1, FAMILY_GC_12_0_0), 0..2, |index| index == 0, never),
            Decision::Refused
        );
        assert!(!choice.on());
        // Nor is it where nothing was decided before.
        let choice = asked();
        assert_eq!(
            choice.decide((1, FAMILY_GC_12_0_0), 0..2, |index| index == 0, never),
            Decision::Refused
        );
        assert!(!choice.on());
    }

    #[test]
    fn a_gpu_that_named_its_family_is_not_queried_again() {
        let choice = asked();
        assert_eq!(open(&choice, 0, &[GFX12, GFX12]), Decision::On);
        // GPU 0 has had work by now, and may be resetting.
        assert_eq!(
            choice.decide((1, FAMILY_GC_12_0_0), 0..2, |_| false, never),
            Decision::On
        );
        // One bound later is the only one asked.
        assert_eq!(open(&choice, 0, &[GFX12]), Decision::On);
        let mut queried = 0;
        let decision = choice.decide(
            (1, FAMILY_GC_12_0_0),
            0..3,
            |_| false,
            |index| {
                assert_eq!(index, 2);
                queried += 1;
                GFX12
            },
        );
        assert_eq!((decision, queried), (Decision::On, 1));
    }

    #[test]
    fn each_line_names_the_option_and_what_radv_runs_with() {
        for decision in [Decision::Off, Decision::On, Decision::Refused] {
            assert!(decision.line().contains(crate::options::RADV_DCC));
            assert_eq!(
                decision.line().contains("RADV_DEBUG=nodcc"),
                decision != Decision::On
            );
        }
    }
}
