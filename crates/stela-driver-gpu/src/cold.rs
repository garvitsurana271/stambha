//! GPU reset while the original configuration and DMA root stay owned: a
//! function-local reset, else the kernel driver's own reset at its probe for
//! a driver that takes the GPU from the firmware itself, else a Secondary
//! Bus Reset of the GPU's own bus. Intel's integrated GPU and AMD's Picasso
//! get none of the claim's: their drivers take them as firmware left them
//! ([`Takeover::Driver`]).
use alloc::{boxed::Box, rc::Rc};
use core::mem::ManuallyDrop;
use stela_driver_base::{
    block::BlockError,
    bus::pci::{
        Bar, CAPABILITY_POWER, CapabilityError, ConfigError, ConfigSpace, Function, ResetMethod,
        capability,
        power::{self, Timer},
        regs,
        requester::{
            self, ClaimError,
            preparation::{self, BoundRequester, PreparingRequester},
        },
    },
};

const DISPLAY: u8 = 3;
const EXPRESS: u8 = 0x10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewError {
    Context,
    Busy,
    Root,
    Cache,
    Retired,
    RegisterReadback,
    ForeignSource,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Clock(power::Error),
    Identity,
    Claim(ClaimError),
    Capability(CapabilityError),
    /// No function-local reset, no driver that resets the GPU itself, no
    /// bus reset, and DMA is not translated.
    ResetUnavailable,
    Views(ViewError),
    Reset(BlockError),
    Preparation(preparation::Error),
}

/// The reset a cold start performed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reset {
    /// FLR or a D3hot soft reset ([`Function::reset`]).
    Function(ResetMethod),
    /// Secondary Bus Reset on the bridge above the GPU's own bus, as Linux
    /// `pci_reset_function` falls back to `pci_parent_bus_reset`.
    SecondaryBus,
    /// None here: the kernel driver takes the GPU from the firmware at its
    /// probe, which checks whether a previous driver left its engines
    /// running and then resets it with its family's own reset, while bus
    /// mastering stays off until the driver turns it on after that check
    /// (amdgpu's `amdgpu_asic_need_reset_on_init` and `amdgpu_asic_reset`:
    /// BACO, mode 1 or mode 2 through the GPU's power or security
    /// processor, or the PCI configuration reset of the older families),
    /// or, on Intel's integrated GPUs, which i915 and xe take as firmware
    /// left them, the engine and GuC resets of their probe ([`Takeover::Driver`]).
    Driver,
}

/// Who takes a GPU from the firmware: the claim, by a reset of its own, or
/// the kernel driver at its probe. Its stack says which, by the device
/// ([`crate::stack::Kernel::takeover`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Takeover {
    /// The claim resets the GPU: a function-local reset, else a reset of its
    /// bus. nouveau's GPUs, and the discrete GPUs of i915 and xe.
    Claim,
    /// The driver resets the GPU at its probe where it has no function-local
    /// reset; one that has one gets it from the claim first. amdgpu's GPUs.
    DriverWithoutFunctionReset,
    /// The driver alone, even where the GPU offers a function-local reset:
    /// Intel's integrated GPU (`00:02.0`), which no Linux driver resets at
    /// its probe. i915 resets its engines there (`sanitize_gpu`) before it
    /// turns bus mastering on, and xe its GuC and GT (`xe_uc_sanitize_reset`);
    /// both take over the picture the firmware left in stolen memory. A
    /// Function Level Reset of the claim's left a Raptor Lake GPU whose
    /// registers all read 0xFFFFFFFF, so neither driver could start it.
    /// AMD's Picasso too (`amdgpu::takeover`), which amdgpu then
    /// takes as it takes an APU without a function-local reset.
    Driver,
}

/// The reset a claim gives a GPU, from the function-local reset it offers
/// (`method`), who takes it from the firmware, whether a reset of its own
/// bus is available, and whether its DMA is translated. Linux
/// `pci_reset_function` falls back from FLR to a D3hot soft reset, then to a
/// reset of the bus the function sits on alone; see [`check_candidate`] for
/// why a claim resets at all.
pub fn plan(
    method: Option<ResetMethod>,
    takeover: Takeover,
    bus_reset: bool,
    translated: bool,
) -> Result<Option<Reset>, Error> {
    match (takeover, method) {
        (Takeover::Driver, _) => Ok(Some(Reset::Driver)),
        (_, Some(method)) => Ok(Some(Reset::Function(method))),
        (Takeover::DriverWithoutFunctionReset, None) => Ok(Some(Reset::Driver)),
        (Takeover::Claim, None) if bus_reset => Ok(Some(Reset::SecondaryBus)),
        (Takeover::Claim, None) if translated => Ok(None),
        (Takeover::Claim, None) => Err(Error::ResetUnavailable),
    }
}

impl Reset {
    /// Whether the claim reset the GPU itself, by a function-local or a
    /// secondary bus reset, which puts its BARs back to the sizes firmware
    /// gave them and ends the picture it scanned out. A driver's own reset
    /// ([`Self::Driver`]) comes only at its probe.
    pub fn by_claim(self) -> bool {
        matches!(self, Self::Function(_) | Self::SecondaryBus)
    }
}

/// The original CPU framebuffer/register writers and their translation owners.
///
/// # Safety
/// This is a real retained root/view owner for the same native bootstrap. It
/// confirms the supplied function against its retained original configuration
/// owner before acknowledging any seal; a BDF/label comparison is insufficient.
/// It excludes firmware, other CPUs and source/work users that could restore an
/// old GPU view. `seal` joins executing CPU writers and makes old framebuffer
/// status/fatal/reclaim/fallback paths unavailable until a new owned framebuffer
/// epoch is installed. It drains their CPU WC stores and completes a safe
/// uncached read from this exact GPU after the fence, so CPU posted writes to
/// this function precede its reset. A CPU fence alone is not that PCI ordering.
/// All original mappings, backing, code and root owners remain held through
/// reset/bind/failure; Drop never reopens old views or reclaims uncertain data.
/// This supplies no DMA drain, no private domain and no new framebuffer grant.
/// Timing and operations are admitted only on the original process/CPU context.
pub unsafe trait Views<C: ConfigSpace>: 'static {
    fn seal(&mut self, function: &mut Function<C>) -> Result<(), ViewError>;
}

/// An original requester/root, or an explicitly unsafe diagnostic peer.
///
/// # Safety
/// The function is the original exclusive physical configuration/reset epoch,
/// already gated for BME/MSI/INTx, with old hardware backing kept. The platform
/// excludes competing firmware/configuration/reset and software producers.
/// `finalize` consumes the same current-epoch stop receipt, drains the ORIGINAL
/// remapper payload path and only then attaches a private domain once. Failure,
/// panic and abandoned Drop retain all uncertain roots/configuration/backing.
/// No new allocation, IRQ route or DMA submission occurs before finalization.
pub unsafe trait Preparation: 'static {
    type Config: ConfigSpace;
    type Bound: 'static;
    type Failure;
    fn function_mut(&mut self) -> &mut Function<Self::Config>;
    /// Whether a Secondary Bus Reset of the function's own bus is offered
    /// and would currently find a bus it may reset. Reads only.
    fn bus_reset_available(&self) -> bool;
    /// Reset the function's own bus, the function's state saved and
    /// restored around it.
    fn reset_bus(&mut self, timer: &dyn Timer) -> Result<(), BlockError>;
    /// # Safety
    /// A function-local reset (FLR or D3hot soft reset) or a Secondary Bus
    /// Reset, and readiness/containment revalidation, completed with CPU
    /// views sealed and all old owners still kept, or the function's driver
    /// resets it itself ([`Reset::Driver`]), or the function has no
    /// reset and the private domain translates its every request, so
    /// engines firmware left running reach only that domain, or its kernel
    /// driver resets it at its probe ([`Reset::Driver`]) before it turns bus
    /// mastering on, which stays off until then. Nothing can rearm the
    /// function before the original root drain and private bind.
    unsafe fn finalize(self) -> Result<Self::Bound, (preparation::Error, Self::Failure)>;
}

// SAFETY: PreparingRequester keeps the original config seal and original Root;
// its consumed receipt validates and drains that same path before binding once.
unsafe impl Preparation for PreparingRequester {
    type Config = stela_driver_base::bus::pci::owned::OwnedConfig;
    type Bound = BoundRequester;
    type Failure = preparation::Failure;
    fn function_mut(&mut self) -> &mut Function<Self::Config> {
        self.function_mut()
    }
    fn bus_reset_available(&self) -> bool {
        self.bus_reset_available()
    }
    fn reset_bus(&mut self, timer: &dyn Timer) -> Result<(), BlockError> {
        self.reset_bus(timer)
    }
    unsafe fn finalize(self) -> Result<Self::Bound, (preparation::Error, Self::Failure)> {
        // SAFETY: Cold reset the function or its bus, or found it has no
        // reset and its DMA translated, and sealed the original CPU views.
        unsafe { self.acknowledge_quiescence() }
            .finalize()
            .map_err(|failure| (failure.error, failure))
    }
}

pub struct Inputs<P: Preparation, V: Views<P::Config>> {
    pub requester: P,
    pub views: V,
    pub timer: Rc<dyn Timer>,
}

struct Pending<P, V> {
    requester: Option<P>,
    views: V,
    timer: Rc<dyn Timer>,
    translated: bool,
    takeover: Takeover,
}

/// A single consumed cold attempt. Abandonment retains the actual inputs.
pub struct Cold<P: Preparation, V: Views<P::Config>> {
    kept: ManuallyDrop<Box<Pending<P, V>>>,
}

#[must_use]
pub struct Failure<P: Preparation, V: Views<P::Config>> {
    pub error: Error,
    _kept: Cold<P, V>,
    _binding: Option<ManuallyDrop<P::Failure>>,
}

/// Private-domain attachment and the still-retained original view/root owners.
/// Unfinished Drop retains both, even after a successful binding.
pub struct Ready<B, V> {
    bound: ManuallyDrop<B>,
    views: ManuallyDrop<V>,
    reset: Option<Reset>,
}
impl<B, V> Ready<B, V> {
    /// The reset the function had or its driver gives it, or None when it
    /// started in the state firmware left, as Linux starts it.
    pub fn reset(&self) -> Option<Reset> {
        self.reset
    }
    /// # Safety
    /// Transfer both owners into the same native function lifetime before any
    /// probe/DMA/IRQ effect. Keep the original view/root guard through endpoint
    /// retirement. This is not authorization to reopen firmware framebuffer
    /// views or release a bound requester without its independent DMA/IRQ proof.
    pub unsafe fn into_parts(self) -> (B, V) {
        (
            ManuallyDrop::into_inner(self.bound),
            ManuallyDrop::into_inner(self.views),
        )
    }
}

fn preflight<C: ConfigSpace>(
    function: &mut Function<C>,
    timer: &dyn Timer,
    translated: bool,
    bus_reset: bool,
    takeover: Takeover,
) -> Result<Option<Reset>, Error> {
    timer.check().map_err(Error::Clock)?;
    // Which vendor's display function it is, is its stack's selection
    // (`GpuStack::select`), which the caller compared with this function.
    if function.class[0] != DISPLAY {
        return Err(Error::Identity);
    }
    // An integrated GPU i915 takes over as driver (the MacBookPro13,3's
    // board GPU) is checked for its identity, header and bus mastering only:
    // firmware leaves its PRI Stopped bit at 0, and i915 resets the engines
    // at probe before it turns on bus mastering, as Linux binds it.
    if matches!(takeover, Takeover::Driver) {
        let identity = function
            .config()
            .read32(0)
            .map_err(|_| Error::Claim(requester::ClaimError::ReadFailed { offset: 0 }))?;
        if identity == u32::MAX
            || identity != u32::from(function.vendor) | u32::from(function.device) << 16
        {
            return Err(Error::Claim(requester::ClaimError::IdentityChanged));
        }
        let actual_class = function
            .config()
            .read32(8)
            .map_err(|_| Error::Claim(requester::ClaimError::ReadFailed { offset: 8 }))?;
        if actual_class == u32::MAX
            || [
                (actual_class >> 24) as u8,
                (actual_class >> 16) as u8,
                (actual_class >> 8) as u8,
            ] != function.class
        {
            return Err(Error::Claim(requester::ClaimError::IdentityChanged));
        }
        let header = function
            .config()
            .read8(0x0e)
            .map_err(|_| Error::Claim(requester::ClaimError::ReadFailed { offset: 0x0e }))?;
        if header == u8::MAX || header & 0x7f != 0 {
            return Err(Error::Claim(requester::ClaimError::UnsupportedHeader(
                header & 0x7f,
            )));
        }
        let command = function
            .config()
            .read16(0x04)
            .map_err(|_| Error::Claim(requester::ClaimError::ReadFailed { offset: 0x04 }))?;
        if command & (1 << 2) != 0 {
            return Err(Error::Claim(requester::ClaimError::Active { offset: 0x04 }));
        }
    } else {
        requester::validate_stopped(function).map_err(Error::Claim)?;
    }
    let mut express = None;
    for entry in capability::capabilities(function.config()) {
        let entry = entry.map_err(Error::Capability)?;
        if entry.id == EXPRESS && express.replace(entry.offset).is_some() {
            return Err(Error::Identity);
        }
    }
    // Linux `pci_reset_function` falls back from FLR to a D3hot soft reset,
    // then to a reset of the bus the function sits on alone. No GPU driver
    // of Linux resets at its probe: each starts what firmware left. Here a
    // reset comes first for every stack, for two reasons. An NVIDIA GPU an
    // earlier run left with its secure region (WPR2) standing fails
    // nouveau's FWSEC-FRTS until it is reset, and translation does not
    // clear that. And a function that keeps what firmware started (an
    // integrated GPU scans out the firmware's picture) keeps doing DMA no
    // domain of Stela's confines while its unit is untranslated. So a
    // function-local reset comes first wherever there is one. Without one,
    // a driver that takes the GPU from the firmware itself (amdgpu, whose
    // GPUs commonly have no FLR and whose D3hot resets nothing) starts it
    // as Linux does: bus mastering stays off until its probe has reset what
    // a previous driver left running with the family's own reset, so no
    // engine of an earlier owner reaches memory first; the firmware's own
    // display engine reads only the GPU's memory or the carve-out the
    // firmware reserved for it. It comes before a bus reset, after which
    // many such GPUs need a power cycle. Else the bus is reset, and only a
    // GPU with neither starts as firmware left it, and only with
    // translation: otherwise an engine firmware left running could write
    // recycled RAM once bus mastering is on. Intel's integrated GPU is the
    // exception ([`Takeover::Driver`]): it is left as firmware left it, in
    // D0, whatever reset it offers, as Linux binds it. Firmware runs none of
    // its engines, and its display engine reads only the stolen memory
    // firmware reserved; its driver resets the engines before bus mastering.
    plan(
        function.reset_method().map_err(Error::Reset)?,
        takeover,
        bus_reset,
        translated,
    )
}

/// Read-only early qualification before native BAR probing/mapping. Success
/// grants no stop, root drain, view seal or private-domain authority; Cold
/// repeats the same checks immediately before its consumed reset attempt.
/// `translated`: whether an active remapper confines the function's DMA.
/// `bus_reset`: whether a Secondary Bus Reset of its bus is available.
/// `takeover`: who takes it from the firmware ([`Takeover`]).
pub fn check_candidate<C: ConfigSpace>(
    function: &mut Function<C>,
    timer: &dyn Timer,
    translated: bool,
    bus_reset: bool,
    takeover: Takeover,
) -> Result<Option<Reset>, Error> {
    preflight(function, timer, translated, bus_reset, takeover)
}
impl<P: Preparation, V: Views<P::Config>> Cold<P, V> {
    pub fn new(inputs: Inputs<P, V>) -> Self {
        Self {
            kept: ManuallyDrop::new(Box::new(Pending {
                requester: Some(inputs.requester),
                views: inputs.views,
                timer: inputs.timer,
                translated: false,
                takeover: Takeover::Claim,
            })),
        }
    }

    /// Let the function's kernel driver take it from the firmware at its
    /// probe, without a reset of Stela's: where it has no function-local
    /// reset ([`Takeover::DriverWithoutFunctionReset`]), or whatever reset it
    /// offers ([`Takeover::Driver`]).
    ///
    /// # Safety
    /// The kernel driver that binds the function resets at its probe what a
    /// previous owner left running, with its own reset, before any engine of
    /// that owner reaches memory ([`Reset::Driver`]): amdgpu checks and
    /// resets before it turns bus mastering on; i915 resets an Intel
    /// integrated GPU's engines before it does, and firmware runs none of
    /// them, its display engine reading only the stolen memory it reserved.
    pub unsafe fn taken_over(mut self, takeover: Takeover) -> Self {
        self.kept.takeover = takeover;
        self
    }

    /// Let a function with no function-local reset start in the state
    /// firmware left, without one.
    ///
    /// # Safety
    /// The private domain the requester binds translates its every request,
    /// so DMA from engines firmware left running reaches only that domain.
    pub unsafe fn translated(mut self) -> Self {
        self.kept.translated = true;
        self
    }

    pub fn quiesce_and_bind(mut self) -> Result<Ready<P::Bound, V>, Failure<P, V>> {
        let attempt = &mut **self.kept;
        let requester = attempt.requester.as_mut().expect("original cold requester");
        let result = (|| {
            let bus_reset = requester.bus_reset_available();
            let reset = preflight(
                requester.function_mut(),
                attempt.timer.as_ref(),
                attempt.translated,
                bus_reset,
                attempt.takeover,
            )?;
            attempt
                .views
                .seal(requester.function_mut())
                .map_err(Error::Views)?;
            let timer = attempt.timer.as_ref();
            match reset {
                Some(Reset::Function(method)) => {
                    if requester
                        .function_mut()
                        .reset(timer)
                        .map_err(Error::Reset)?
                        != Some(method)
                    {
                        return Err(Error::ResetUnavailable);
                    }
                }
                Some(Reset::SecondaryBus) => requester.reset_bus(timer).map_err(Error::Reset)?,
                // Bus mastering is off (`validate_stopped` above and below);
                // the driver resets the GPU before it turns it on.
                Some(Reset::Driver) | None => {}
            }
            if matches!(attempt.takeover, Takeover::Driver) {
                // An integrated GPU its driver takes over keeps what firmware
                // left, including a PRI whose Stopped bit reads 0; only bus
                // mastering must stay off here.
                let command = requester
                    .function_mut()
                    .config()
                    .read16(0x04)
                    .map_err(|_| {
                        Error::Claim(requester::ClaimError::ReadFailed { offset: 0x04 })
                    })?;
                if command & (1 << 2) != 0 {
                    return Err(Error::Claim(requester::ClaimError::Active { offset: 0x04 }));
                }
            } else {
                requester::validate_stopped(requester.function_mut()).map_err(Error::Claim)?;
            }
            Ok(reset)
        })();
        let reset = match result {
            Ok(reset) => reset,
            Err(error) => {
                return Err(Failure {
                    error,
                    _kept: self,
                    _binding: None,
                });
            }
        };

        let requester = attempt.requester.take().expect("original cold requester");
        // SAFETY: this exact function completed its reset or its bus's, or its
        // driver resets it before bus mastering, or it has none and its DMA
        // is translated, and stopped revalidation.
        // The original CPU views remain parked through the root drain and bind.
        match unsafe { requester.finalize() } {
            Ok(bound) => {
                let bound = ManuallyDrop::new(bound);
                // SAFETY: finalization acknowledged the original binding; take
                // this consumed envelope once, and transfer its exact views.
                let inputs = unsafe { ManuallyDrop::take(&mut self.kept) };
                Ok(Ready {
                    bound,
                    views: ManuallyDrop::new(inputs.views),
                    reset,
                })
            }
            Err((error, failure)) => Err(Failure {
                error: Error::Preparation(error),
                _kept: self,
                _binding: Some(ManuallyDrop::new(failure)),
            }),
        }
    }
}

/// Why a GPU's register BAR cannot be the register window its driver maps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegisterBar {
    /// The BAR decodes nothing: it reads as unimplemented.
    Absent,
    /// The BAR is an I/O BAR.
    Io,
    /// An NVIDIA GPU's BAR 0 is prefetchable, where NVIDIA's register
    /// window is not.
    Prefetchable,
    /// The BAR is smaller than one page.
    Small,
    /// The BAR holds no address: firmware assigned it none, and nothing here
    /// assigns one as Linux's resource allocator would.
    Unassigned,
}

/// PCI vendor ID of NVIDIA, whose register window is never prefetchable.
const NVIDIA: u16 = 0x10de;

/// Check that `bar` is the register window of a GPU from `vendor`: an
/// assigned memory BAR of at least `page` bytes, non-prefetchable on an
/// NVIDIA GPU. Intel's GTTMMADR from Meteor Lake on (Arc 7d55, Lunar Lake
/// 64a0, Panther Lake b090) is a 64-bit prefetchable BAR 0, which Linux's
/// xe maps uncached with `pci_iomap` as any other; the register mapping
/// here is uncached whatever the BAR says.
pub fn register_bar(bar: Option<Bar>, page: u64, vendor: u16) -> Result<(), RegisterBar> {
    match bar {
        None => Err(RegisterBar::Absent),
        Some(Bar::Io { .. }) => Err(RegisterBar::Io),
        Some(Bar::Memory {
            prefetchable: true, ..
        }) if vendor == NVIDIA => Err(RegisterBar::Prefetchable),
        Some(Bar::Memory { size, .. }) if size < page => Err(RegisterBar::Small),
        Some(Bar::Memory { address: 0, .. }) => Err(RegisterBar::Unassigned),
        Some(Bar::Memory { .. }) => Ok(()),
    }
}

/// What [`enable_decode`] found before it changed anything.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Decode {
    /// The power state the function was in: 0 for D0, 3 for D3hot.
    pub power_state: u8,
    /// Memory decoding was off. Firmware assigns every BAR but turns on
    /// decoding only for the devices its own drivers start, so a hybrid
    /// laptop's discrete GPU that shows no boot screen is left with it off.
    pub memory_was_off: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecodeError {
    Capability(CapabilityError),
    /// The power-up to D0 failed.
    Power(BlockError),
    Config(ConfigError),
    /// The Command register did not keep memory decoding on.
    Readback {
        command: u16,
    },
}

/// Bring the function to D0 and turn its memory decoding on, as Linux
/// `pci_enable_device` does before a driver touches a BAR:
/// `pci_set_power_state(D0)`, whose `pci_power_up` restores the BARs a D3hot
/// soft reset cleared, then `pci_enable_resources`, which sets the Command
/// register's memory bit. Bus mastering, I/O decoding and INTx stay as they
/// are. The caller has checked BAR 0 with [`register_bar`] and every memory
/// BAR against the host's apertures, where Linux refuses a BAR its resource
/// tree does not hold.
pub fn enable_decode<C: ConfigSpace>(
    function: &mut Function<C>,
    timer: &dyn Timer,
) -> Result<Decode, DecodeError> {
    let mut power_state = 0;
    for entry in capability::capabilities(function.config()) {
        let entry = entry.map_err(DecodeError::Capability)?;
        if entry.id == CAPABILITY_POWER {
            let control = function
                .config()
                .read16(entry.offset + 4)
                .map_err(DecodeError::Config)?;
            if control == u16::MAX {
                return Err(DecodeError::Power(BlockError::Unsupported(
                    "PCI function does not answer",
                )));
            }
            power_state = (control & 3) as u8;
            break;
        }
    }
    if power_state != 0 {
        function.power_up(timer).map_err(DecodeError::Power)?;
    }
    let config = function.config();
    let command = config.read16(regs::COMMAND).map_err(DecodeError::Config)?;
    if command == u16::MAX {
        return Err(DecodeError::Readback { command });
    }
    let memory_was_off = command & regs::COMMAND_MEMORY == 0;
    if memory_was_off {
        config
            .write16(regs::COMMAND, command | regs::COMMAND_MEMORY)
            .map_err(DecodeError::Config)?;
        let observed = config.read16(regs::COMMAND).map_err(DecodeError::Config)?;
        if observed == u16::MAX || observed & regs::COMMAND_MEMORY == 0 {
            return Err(DecodeError::Readback { command: observed });
        }
    }
    Ok(Decode {
        power_state,
        memory_was_off,
    })
}

#[cfg(test)]
mod tests;
