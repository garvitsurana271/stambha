//! Conventional HDA through one original-root/config/BAR/DMA lifetime.
use super::{Failure, NativeServices, ServiceError, map};
use crate::{
    Clock,
    audio::{
        self, PcmFormat,
        hda::{self, CodecFailure, CodecGraph, CodecSetup, LiveStatus, PinOptions, StreamId},
    },
    bus::{
        mmio::{Mmio, owned::Mapping},
        pci::Address,
    },
    probe::Error,
};
use alloc::{boxed::Box, string::String, vec::Vec};
mod lifetime;
pub use lifetime::Error as RetirementError;
use lifetime::{Inputs, Native};

/// HD Audio BAR0 through its actual owned uncached mapping/native widths.
pub struct Bar0 {
    mmio: Mmio,
    bytes: usize,
    mapping: Mapping,
}
impl hda::Registers for Bar0 {
    fn region_bytes(&self) -> usize {
        self.bytes
    }
    fn read8(&mut self, o: usize) -> u8 {
        self.mmio.read8(o)
    }
    fn read16(&mut self, o: usize) -> u16 {
        self.mmio.read16(o)
    }
    fn read32(&mut self, o: usize) -> u32 {
        self.mmio.read32(o)
    }
    fn write8(&mut self, o: usize, v: u8) {
        self.mmio.write8(o, v);
    }
    fn write16(&mut self, o: usize, v: u16) {
        self.mmio.write16(o, v);
    }
    fn write32(&mut self, o: usize, v: u32) {
        self.mmio.write32(o, v);
    }
}
pub struct Codec {
    pub graph: CodecGraph,
    pub setup: Result<CodecSetup, audio::Error>,
}
/// The real register provider/core/DMA allocator never escape independently.
/// Discovery is metadata; a retained success alone is not guest audio readiness.
pub struct Host {
    pub location: String,
    owner: Native<Bar0, audio::Timing<Clock>>,
    pub codecs: Vec<Codec>,
    pub codec_failures: Vec<CodecFailure>,
    pub discovery_error: Option<audio::Error>,
    /// The identity controls (TCSEL, snoop) that read back other than
    /// written, which Linux's `azx_init_pci` goes on past as this does.
    pub control_readbacks: hda::pci::ControlReadbacks,
    /// The DSP class an Intel controller was found in, which runs as plain
    /// HD Audio ([`hda::pci::DSP_CLASSES`]); `None` in the HD Audio class.
    pub dsp_class: Option<[u8; 3]>,
}

/// The line of a controller found in a DSP class: it runs as plain HD
/// Audio, as Linux's `snd_intel_dsp_driver_probe` selects without SoundWire,
/// and the digital microphones only the DSP reaches are lost.
pub fn dsp_mode_line(location: &str, class: [u8; 3]) -> String {
    alloc::format!(
        "HOST HD AUDIO {location}: Intel audio in DSP mode (class {:02x}{:02x}{:02x}), run as \
         plain HD Audio as Linux runs it without SoundWire: the codec on the HD Audio link plays \
         the speakers and the headphone jack; the digital microphones, if the PC has them, need \
         the DSP and are not available\n",
        class[0],
        class[1],
        class[2]
    )
}

/// The line of a DSP-class controller that started no output: no analog
/// codec answered on its link (none there, or the DSP holding the link), so
/// the speakers are on SoundWire or I2S, which only the DSP drives.
pub fn dsp_no_output_line(location: &str) -> String {
    alloc::format!(
        "HOST HD AUDIO {location}: no analog codec answers on this DSP-mode controller's HD \
         Audio link, so its speakers are on SoundWire or I2S, which need the DSP: no sound from \
         it\n"
    )
}

/// What an output pin is to its codec, as Linux's parser assigns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputRole {
    Speaker,
    LineOut,
    Headphone,
}

/// A running analog playback stream ([`Host::start_output`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub codec: u8,
    pub vendor_id: u32,
    pub role: OutputRole,
    pub pin: u8,
    pub converter: u8,
    pub format: PcmFormat,
    pub ring_bytes: usize,
    stream: StreamId,
}

/// Why [`Host::start_output`] started none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputError {
    /// No codec that set up names a speaker, line out or headphone pin
    /// with a path from a converter that plays 48 kHz PCM.
    NoAnalogOutput,
    /// The driver refused the stream, its route or its start.
    Driver {
        codec: u8,
        pin: u8,
        converter: u8,
        error: RetirementError,
    },
}

/// The live ring: 32 periods of 1024 frames, 683 ms at 48 kHz, so a
/// service turn hundreds of milliseconds late still finds the queued span.
const OUTPUT_FRAMES_PER_PERIOD: usize = 1024;
const OUTPUT_PERIODS: usize = 32;
/// The sample sizes tried, the first a converter takes.
const OUTPUT_BITS: [u8; 4] = [16, 24, 32, 20];

/// The output pins of `codec` in the order one is tried: a headphone with
/// something plugged in, then the speaker, the line out and the headphone.
fn output_order(
    pins: hda::OutputPins,
    setup: &CodecSetup,
    plugged: impl FnOnce(u8) -> bool,
) -> Vec<(OutputRole, u8)> {
    let (speaker, headphone) = match setup {
        // The pins Linux's ALC256 init ran on.
        CodecSetup::Alc256(report) => (
            report.speaker_pin.or(pins.speaker),
            pins.headphone.map(|_| report.headphone_pin),
        ),
        _ => (pins.speaker, pins.headphone),
    };
    let mut order = Vec::new();
    let in_use = headphone.is_some_and(|pin| match setup {
        CodecSetup::Alc256(report) => report.headphone_sense.is_some_and(|sense| sense.present),
        _ => plugged(pin),
    });
    if in_use {
        order.push((OutputRole::Headphone, headphone.unwrap()));
    }
    order.extend(speaker.map(|pin| (OutputRole::Speaker, pin)));
    order.extend(pins.line.map(|pin| (OutputRole::LineOut, pin)));
    if !in_use {
        order.extend(headphone.map(|pin| (OutputRole::Headphone, pin)));
    }
    order
}

/// The converters of `graph` with a path to `pin`, in node order, each
/// with the first 48 kHz stereo format it plays.
fn converters(graph: &CodecGraph, pin: u8) -> Vec<(hda::AnalogRoute, PcmFormat)> {
    graph
        .groups
        .iter()
        .flat_map(|group| &group.widgets)
        .filter(|widget| widget.kind == hda::WidgetKind::Output)
        .filter_map(|widget| {
            let route = graph
                .analog_route(audio::Direction::Playback, pin, widget.node)
                .ok()?;
            let format = OUTPUT_BITS
                .into_iter()
                .map(|bits| PcmFormat {
                    rate: 48_000,
                    bits,
                    channels: 2,
                })
                .find(|format| widget.pcm.supports(*format))?;
            Some((route, format))
        })
        .collect()
}

impl Host {
    /// Explicit one-shot hardware/root/lease/Attachment/mapping retirement.
    /// Failure and unwind keep the complete graph and permanently close entry.
    pub fn shutdown(&mut self) -> Result<(), RetirementError> {
        self.owner.close()
    }

    /// Start one analog playback stream for live writes, on the first
    /// codec that set up with an output pin Linux's parser assigns
    /// (`CodecGraph::output_pins`; an ALC256's are the ones its init ran
    /// on): a headphone something is plugged into, else the speaker, the
    /// line out, then the headphone, from the first converter with a path
    /// to it, at 48 kHz stereo in the first sample size it plays of 16, 24,
    /// 32 and 20 bits. The route is the standard one each codec's vendor
    /// setup takes (`Controller::configure_analog_route`): 0 dB amplifiers,
    /// the pin's output (and headphone amplifier) on, EAPD on where the pin
    /// has it. The ring starts silent.
    pub fn start_output(&mut self) -> Result<Output, OutputError> {
        for index in 0..self.codecs.len() {
            let Ok(setup) = &self.codecs[index].setup else {
                continue;
            };
            let graph = &self.codecs[index].graph;
            let owner = &mut self.owner;
            let order = output_order(graph.output_pins(), setup, |pin| {
                owner.pin_sense(graph, pin).is_ok_and(|sense| sense.present)
            });
            for (role, pin) in order {
                let Some(caps) = graph.widget(pin).and_then(|widget| widget.pin_capabilities)
                else {
                    continue;
                };
                let options = PinOptions::Playback {
                    headphone: role == OutputRole::Headphone && caps & (1 << 3) != 0,
                    eapd: (caps & (1 << 16) != 0).then_some(true),
                };
                let Some((route, format)) = converters(graph, pin).into_iter().next() else {
                    continue;
                };
                let frame = format.frame_bytes().map_err(|error| OutputError::Driver {
                    codec: graph.address,
                    pin,
                    converter: route.converter(),
                    error: RetirementError::Controller(error),
                })?;
                let period = frame * OUTPUT_FRAMES_PER_PERIOD;
                let stream = owner
                    .open_playback(graph, &route, options, format, period, OUTPUT_PERIODS)
                    .map_err(|error| OutputError::Driver {
                        codec: graph.address,
                        pin,
                        converter: route.converter(),
                        error,
                    })?;
                return Ok(Output {
                    codec: graph.address,
                    vendor_id: graph.vendor_id,
                    role,
                    pin,
                    converter: route.converter(),
                    format,
                    ring_bytes: period * OUTPUT_PERIODS,
                    stream,
                });
            }
        }
        Err(OutputError::NoAnalogOutput)
    }

    /// Look at `output`: what it holds and has room for, its played bytes
    /// zeroed.
    pub fn output_status(&mut self, output: &Output) -> Result<LiveStatus, RetirementError> {
        self.owner.playback_status(output.stream)
    }

    /// Queue `pcm`, whole frames of `output.format`, on `output`; returns
    /// the bytes that fitted.
    pub fn output_write(&mut self, output: &Output, pcm: &[u8]) -> Result<usize, RetirementError> {
        self.owner.write_playback(output.stream, pcm)
    }
}
struct ColdOwner {
    requester: Option<crate::bus::pci::requester::preparation::PreparingRequester>,
    mapping: Option<Mapping>,
    minimum: Option<alloc::rc::Rc<dyn crate::bus::pci::power::Timer>>,
}
impl Drop for ColdOwner {
    fn drop(&mut self) {
        core::mem::forget(self.requester.take());
        core::mem::forget(self.mapping.take());
        core::mem::forget(self.minimum.take());
    }
}
/// With `host_audio` (`--audio`, the guest's sound played on the host),
/// the controller is bound and its codecs set up, the mount's cold grant
/// supplying its original users' retirement
/// ([`lifetime::OriginalUsers::from_cold_grant`]); without it this factory
/// performs source containment, then retains and refuses before bind
/// (`OriginalUsersUnavailable`), as every boot did before the option.
///
/// # Safety
/// NativeServices ownership, calibrated clock and original D0/decode/power
/// hold. Conventional identity alone cannot exclude firmware/AML/SMM/DSP users.
/// Their original root/backing and competing-owner exclusions remain required.
/// With `host_audio`, the requester `services` prepares is under the mount's
/// cold grant (`NativeServices::prepare_requester`), as
/// `OriginalUsers::from_cold_grant` requires.
#[expect(
    clippy::result_large_err,
    reason = "A failed HDA attach keeps its typed cause and all original resource owners"
)]
pub(in crate::probe) unsafe fn attach(
    services: &dyn NativeServices,
    address: Address,
    clock: Clock,
    minimum: alloc::rc::Rc<dyn crate::bus::pci::power::Timer>,
    host_audio: bool,
) -> Result<Host, Failure> {
    minimum.check().map_err(|error| {
        (
            Error::HdaNative(RetirementError::Controller(audio::Error::MinimumDelay(
                error,
            ))),
            None,
        )
    })?;
    // Check the largest selected conventional-core wait before any config or
    // vendor effect. Generic clock metadata alone does not qualify a timer.
    clock
        .check_duration(1_000_000)
        .map_err(|error| (Error::HdaNative(RetirementError::Clock(error)), None))?;
    let mut requester = services
        .prepare_requester(address)
        .map_err(|e| (Error::Native(e), None))?;
    // The class it was found in: a DSP one runs as plain HD Audio.
    let dsp_class = hda::pci::identify(requester.function_mut())
        .ok()
        .filter(|identity| identity.dsp_class())
        .map(|identity| identity.class);
    let mut cold = ColdOwner {
        requester: Some(requester),
        mapping: None,
        minimum: Some(minimum),
    };
    // Linux `azx_probe` -> `pci_enable_device`: D0 first (`pci_power_up`,
    // which also restores BARs a D3hot soft reset cleared), then memory
    // decode, with Bus Master left as it was. Firmware that never used the
    // controller may leave it in D3hot or with decode off (an AMD laptop's
    // 1022:15e3 behind its GPU's bridge), which the cold preflight refused
    // as PowerNotReady.
    if let Err(error) = enable_memory(
        cold.requester.as_mut().unwrap().function_mut(),
        cold.minimum.as_deref().unwrap(),
    ) {
        return Err((error, Some(Box::new(cold))));
    }
    let bars = match cold.requester.as_mut().unwrap().function_mut().bars() {
        Ok(bars) => bars,
        Err(error) => return Err((error.into(), Some(Box::new(cold)))),
    };
    let mapping = match map(services, address, &bars, 0) {
        Ok(m) => m,
        Err(e) => return Err((Error::Native(e), Some(Box::new(cold)))),
    };
    cold.mapping = Some(mapping);
    let bar = bars[0].expect("map checked BAR0");
    let window = (|| {
        let mapping = cold.mapping.as_ref().unwrap();
        let bytes = mapping.bytes()?;
        Ok((mapping.address(0, bytes)?, bytes))
    })();
    let (window, bytes) = match window {
        Ok(v) => v,
        Err(e) => {
            return Err((
                Error::Native(ServiceError::Mapping(e)),
                Some(Box::new(cold)),
            ));
        }
    };
    let registers = Bar0 {
        // SAFETY: exactly this original owned UC BAR0; Native outer owner
        // keeps actual mapping across constructor error and callback unwind.
        mmio: unsafe { Mmio::new(window.as_ptr() as u64, bytes) },
        bytes,
        mapping: cold.mapping.take().unwrap(),
    };
    let original_users = if host_audio {
        // SAFETY: the requester `services.prepare_requester` returned above,
        // under its cold grant (this function's contract).
        match unsafe { lifetime::OriginalUsers::from_cold_grant(cold.requester.as_mut().unwrap()) }
        {
            Ok(users) => Some(users),
            Err(error) => {
                return Err((
                    Error::HdaNative(RetirementError::Mapping(error)),
                    Some(Box::new(cold)),
                ));
            }
        }
    } else {
        None
    };
    let inputs = Inputs {
        requester: cold.requester.take().unwrap(),
        registers,
        clock: audio::Timing::new(clock, cold.minimum.take().unwrap()),
        pages: services.pages(),
        bar,
        // Post-EBS serialization, source masks or polled operation do not
        // construct this; without `--audio` Native retains/refuses before
        // root drain/bind.
        original_users,
    };
    let mut owner = match Native::new(inputs) {
        Ok(owner) => owner,
        Err(failure) => {
            let error = failure
                .construction_error()
                .cloned()
                .map_or(Error::HdaNative(failure.error), Error::Device);
            return Err((error, Some(Box::new(failure))));
        }
    };
    let discovery = match owner.discover_and_setup() {
        Ok(d) => d,
        Err(error) => return Err((Error::HdaNative(error), Some(Box::new(owner)))),
    };
    Ok(Host {
        location: alloc::format!("{address}"),
        owner,
        codecs: discovery.codecs,
        codec_failures: discovery.codec_failures,
        discovery_error: discovery.discovery_error,
        control_readbacks: discovery.control_readbacks,
        dsp_class,
    })
}

/// D0, then memory decode on, as Linux `pci_enable_device` leaves a
/// function before `azx_probe` maps BAR0. Bus Master and INTx are left as
/// they are: the cold stage stops inherited engines before any of its own.
#[expect(
    clippy::result_large_err,
    reason = "The probe's shared error keeps the exact PCI cause, as the other attaches' do"
)]
fn enable_memory<C: crate::bus::pci::ConfigSpace>(
    function: &mut crate::bus::pci::Function<C>,
    minimum: &dyn crate::bus::pci::power::Timer,
) -> Result<(), Error> {
    use crate::bus::pci::regs;
    function.power_up(minimum)?;
    let config = function.config();
    let command = config.read16(regs::COMMAND)?;
    if command == u16::MAX {
        return Err(Error::HdaNative(RetirementError::Pci(
            hda::pci::AttachError::PowerNotReady,
        )));
    }
    if command & regs::COMMAND_MEMORY == 0 {
        config.write16(regs::COMMAND, command | regs::COMMAND_MEMORY)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
