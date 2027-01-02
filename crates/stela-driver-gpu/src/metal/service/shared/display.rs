//! Display compositions the platform asks for, outside the guest's calls.
//!
//! The display model offers each composed swap to the host's display on
//! the processor that presented it. A display whose scanout buffers are
//! shared with the service's device has the GPU compose the frame
//! ([`crate::metal::device::display`]): a turn within the wait bound
//! commits the composition, and the platform flips the buffer once the
//! published completion, or a free turn's poll, shows it complete. A
//! device lost or replaced since the buffers were shared refuses them.
use super::SharedService;
use crate::metal::{
    device::{
        display::{DisplayFrame, DisplayImageInfo, ScanoutBuffer},
        resources::ReadBack,
    },
    error::{Error, Result},
    service::Service,
    shader::Compiler,
    vulkan::backend::Backend,
};
use alloc::vec::Vec;

/// A display's scanout buffers the service's device imported, and the
/// device's generation then.
#[derive(Debug)]
pub struct DisplayTarget {
    epoch: u64,
    scanouts: Vec<ScanoutBuffer>,
}

impl DisplayTarget {
    /// The generation of the device that imported the buffers
    /// ([`SharedService::generation`]).
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn len(&self) -> usize {
        self.scanouts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.scanouts.is_empty()
    }
}

impl<B: Backend, C: Compiler + 'static> SharedService<B, C> {
    /// The generation of the device the service serves now: it advances
    /// each time a reopened device replaces a lost one, so a display whose
    /// buffers the lost device held shares them again once it differs.
    pub fn generation(&self) -> u64 {
        self.read_backs.generation.current()
    }

    /// Imports a display's scanout buffers, each a dma-buf descriptor and
    /// its bytes. Every descriptor is the driver's once this succeeds. On
    /// error the returned count is the leading descriptors the driver owns —
    /// including the failing one when its import had transferred ownership
    /// before a later step failed — and the caller closes the rest.
    pub fn share_scanouts(&self, buffers: &[(i32, u64)]) -> (Result<DisplayTarget>, usize) {
        match self.in_turn(|service| {
            let device = service.device();
            if device.is_lost() {
                return (Err(Error::DeviceLost), 0);
            }
            // Read inside the turn: a reopen that finished while this call
            // waited for it imports into the new device, and the target must
            // name that device's generation.
            let epoch = self.read_backs.generation.current();
            let mut scanouts = Vec::new();
            for &(fd, bytes) in buffers {
                match device.import_scanout(fd, bytes) {
                    Ok(scanout) => scanouts.push(scanout),
                    Err(failure) => {
                        // The failing descriptor is the driver's too when its
                        // import had succeeded before placement failed:
                        // count it as consumed so the caller does not close
                        // it, and leave pre-import descriptors caller-owned.
                        let consumed = scanouts.len() + usize::from(failure.taken);
                        for scanout in scanouts {
                            device.release_scanout(scanout);
                        }
                        return (Err(failure.error), consumed);
                    }
                }
            }
            (Ok(DisplayTarget { epoch, scanouts }), buffers.len())
        }) {
            Ok((result, consumed)) => (result, consumed),
            Err(error) => (Err(error), 0),
        }
    }

    /// Frees `target`'s buffers once no composition writes them; those of a
    /// device since replaced went with it.
    pub fn release_display(&self, target: DisplayTarget) {
        if target.epoch != self.read_backs.generation.current() {
            return;
        }
        self.call(|service| {
            for scanout in target.scanouts {
                service.device().release_scanout(scanout);
            }
        });
    }

    /// Commits the composition of `frame` into `target`'s buffer `index`,
    /// answering the command buffer whose completion makes it the
    /// display's, and how many of its layers are composed from a device
    /// copy of their planes.
    pub fn compose_display(
        &self,
        target: &DisplayTarget,
        index: usize,
        frame: &DisplayFrame,
    ) -> Result<(u64, u64)> {
        let scanout = target.scanouts.get(index).ok_or(Error::Invalid(
            "a display composition names a shared buffer",
        ))?;
        self.in_turn(|service| {
            if target.epoch != self.read_backs.generation.current() {
                return Err(Error::DeviceLost);
            }
            let device = service.device();
            let serial = device.compose_display(scanout, frame)?;
            Ok((serial, device.take_display_copies()))
        })?
    }

    /// Copies `frame`'s bottom two-plane surface into `target`'s buffer
    /// `index` with the copy engine, for a CPU that decodes it, answering
    /// the command buffer's serial, the color plane's bytes per row and the
    /// surface's height.
    pub fn gather_display(
        &self,
        target: &DisplayTarget,
        index: usize,
        frame: &DisplayFrame,
    ) -> Result<(u64, u32, u32)> {
        let scanout = target
            .scanouts
            .get(index)
            .ok_or(Error::Invalid("a display gather names a shared buffer"))?;
        self.in_turn(|service| {
            if target.epoch != self.read_backs.generation.current() {
                return Err(Error::DeviceLost);
            }
            service.device().gather_display(scanout, frame)
        })?
    }

    /// The layers, extent and formats of `surface`'s working image, for a
    /// probe's log.
    pub fn display_image_info(&self, surface: u32) -> Result<Option<DisplayImageInfo>> {
        self.in_turn(|service| service.device().display_image_info(surface))
    }

    /// Starts a read of `surface`'s working image, as the GPU rendered it,
    /// into host-cached memory by the read-back path a managed texture's
    /// `getBytes` takes, and answers it with the color plane's bytes per row
    /// and the surface's height. The generation is read in the same turn
    /// that starts the read: completion and release must name the device
    /// that made it, not whatever device is current when they are asked.
    pub fn begin_display_read_back(
        &self,
        key: u64,
        surface: u32,
    ) -> Result<(u64, (ReadBack, u32, u32, u32, u32, bool))> {
        self.in_turn(|service| {
            let epoch = self.read_backs.generation.current();
            service
                .device()
                .begin_display_read_back(key, surface)
                .map(|read| (epoch, read))
        })?
    }

    /// [`Self::begin_display_read_back`] for texture `texture` over the
    /// surface, whether or not the last encode named it.
    pub fn begin_display_read_back_of(
        &self,
        key: u64,
        surface: u32,
        texture: u32,
    ) -> Result<(u64, (ReadBack, u32, u32, u32, u32, bool))> {
        self.in_turn(|service| {
            let epoch = self.read_backs.generation.current();
            service
                .device()
                .begin_display_read_back_of(key, surface, texture)
                .map(|read| (epoch, read))
        })?
    }

    /// Starts the read of the device copy of `surface`'s color plane, whose
    /// codes the host cannot reach through the guest planes.
    pub fn begin_display_planes_read_back(
        &self,
        key: u64,
        surface: u32,
    ) -> Result<(u64, (ReadBack, u32, u32, u32))> {
        self.in_turn(|service| {
            let epoch = self.read_backs.generation.current();
            service
                .device()
                .begin_display_planes_read_back(key, surface)
                .map(|read| (epoch, read))
        })?
    }

    /// Whether display read-back `read_back` of the device of generation
    /// `epoch` completed, or why it cannot: `None` once that device was lost
    /// or replaced, and `Err` when its submission was refused, its staging
    /// then holding nothing the GPU wrote.
    pub fn display_read_back_complete(
        &self,
        epoch: u64,
        read_back: &ReadBack,
    ) -> Option<Result<bool>> {
        let done = self.serial_done(epoch, read_back.serial())?;
        // The display's read-backs are its queue's, key 0. A refusal is
        // taken once, and only where one is outstanding: the common path
        // holds no turn.
        if !done || !self.refusing() {
            return Some(Ok(done));
        }
        // The turn can replace a lost device, which ends the generation: a
        // read of the old one must not take the replacement's refusal.
        let mut stale = false;
        let mut taken = None;
        let turned = self.in_turn(|service| {
            stale = self.read_backs.generation.current() != epoch;
            if !stale {
                taken = service.device().take_submit_failure(0, read_back.serial());
            }
        });
        match turned {
            // No turn to check the refusal: do not report a read that may
            // hold nothing the GPU wrote as complete.
            Err(_) => Some(Ok(false)),
            Ok(()) if stale => None,
            Ok(()) => match taken {
                Some(error) => Some(Err(error)),
                None => Some(Ok(true)),
            },
        }
    }

    /// Runs `body` under the generation reader guard for `epoch`: the
    /// device generation cannot retire (freeing its memory) while the
    /// guard is held. `None` once that generation has ended.
    pub fn with_generation<T>(&self, epoch: u64, body: impl FnOnce() -> T) -> Option<T> {
        self.read_backs.generation.read(epoch, body)
    }

    /// Frees `read_back`'s memory in the next turn, unless its device was
    /// lost or replaced, which took the memory with it.
    pub fn release_display_read_back(&self, epoch: u64, read_back: ReadBack) {
        if epoch == self.read_backs.generation.current() {
            self.retire_read_back(epoch, read_back);
        }
    }

    /// Whether composition `serial` into `target` completed; `None` once
    /// the device that shares it was lost or replaced.
    pub fn display_composed(&self, target: &DisplayTarget, serial: u64) -> Option<bool> {
        self.serial_done(target.epoch, serial)
    }

    /// Runs `body` on the service in a turn, unless the wait bound passes
    /// first ([`Self::set_wait_bound`]).
    fn in_turn<R>(&self, body: impl FnOnce(&mut Service<B, C>) -> R) -> Result<R> {
        let mut turn = self
            .turn_within((self.host.ticks)())
            .ok_or(Error::Unsupported("a turn at the busy GPU service"))?;
        turn.catch_up();
        let (mut body, mut result) = (Some(body), None);
        (self.host.run)(self.host.stack, &mut || {
            if let Some(body) = body.take() {
                // A display turn frees what last turn's read-backs retired,
                // which no guest call may come to drain once it stops.
                self.free_read_backs(&mut turn);
                result = Some(body(&mut turn));
            }
        });
        Ok(result.expect("the platform runs what it is given"))
    }
}
