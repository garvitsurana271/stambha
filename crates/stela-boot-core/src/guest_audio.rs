//! The guest's sound on its way to the host (`--audio`). macOS plays into
//! the USB Audio Class 2.0 speaker on its native hub
//! (`stela_soc::usb::audio`), which holds 200 ms of 48 kHz stereo frames as
//! 32-bit samples, MSB-aligned. A service turn takes them and hands them to
//! a [`Router`], which either writes them to a host output in that
//! output's own format or drops them, counted, when no host output started,
//! saying why once.
//!
//! The guest's clock and the host's drift apart, and service turns come
//! late (50 to 90 ms between turns on a busy laptop), so the router keeps
//! what the output holds between [`LOW_FRAMES`] and [`HIGH_FRAMES`], as
//! the USB sink on upstream's `future/guest-audio` does. The frames in hand
//! count toward every mark, as they continue the sound without a gap:
//!
//! - A stream's first frames go behind silence that brings the output to
//!   [`REFILL_FRAMES`] with them, so the reserve is there before the sound
//!   starts and never has to be put inside it.
//! - An output that ran dry while the guest streams, or that is below the
//!   low mark even with the frames in hand, is an underrun, counted. Silence
//!   before the frames brings it to [`REFILL_FRAMES`] again, or none does
//!   when the late frames alone reach that.
//! - A stream's last frames ([`Router::finish`]) go out as they are, since
//!   nothing after them needs a reserve.
//! - Frames past the high mark are dropped.
//!
//! Every count is in stereo frames.
//!
//! The format is converted, never guessed: 16-bit output takes each
//! sample's top 16 bits; 20, 24 and 32-bit output a 32-bit container with
//! the sample MSB-justified and the bits below the resolution cleared (as
//! Linux's HDA PCM carries them); a mono output the average of the two
//! channels, and an output of more channels the stereo pair in its first
//! two, the rest silent. An output at another rate than 48 kHz, of 8-bit
//! samples or of no channels is refused with a line, and the frames then
//! dropped: there is no rate conversion.
use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::fmt;
use stela_drivers::audio::PcmFormat;
use stela_soc::usb::audio::{CHANNELS, Counters as GuestCounters, RATE};

/// Frames per millisecond at the guest's rate.
const MS: usize = RATE as usize / 1000;
/// The least an output should hold, with the frames in hand, while the
/// guest streams: 40 ms, so a service 50 ms late after a refill still finds
/// frames queued.
pub const LOW_FRAMES: usize = 40 * MS;
/// What silence brings an output up to, with the frames in hand, at a
/// stream's start and after an underrun: 60 ms.
pub const REFILL_FRAMES: usize = 60 * MS;
/// The most an output holds; frames past it are dropped: 120 ms.
pub const HIGH_FRAMES: usize = 120 * MS;

/// Why a host output's format is not played.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Another rate than the guest's 48 kHz: no rate conversion.
    Rate(u32),
    /// A resolution with no signed container (8-bit HDA PCM is unsigned).
    Bits(u8),
    Channels(u8),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rate(rate) => write!(
                f,
                "rate={rate}: the guest speaker runs at {RATE} Hz and nothing converts the rate"
            ),
            Self::Bits(bits) => write!(f, "bits={bits}: only 16, 20, 24 and 32-bit samples"),
            Self::Channels(channels) => write!(f, "channels={channels}"),
        }
    }
}

/// The guest's frames in one host output's format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoder {
    format: PcmFormat,
    /// Bytes of one sample's container.
    container: usize,
}

impl Encoder {
    pub fn new(format: PcmFormat) -> Result<Self, Refusal> {
        if format.rate != RATE {
            return Err(Refusal::Rate(format.rate));
        }
        let container = match format.bits {
            16 => 2,
            20 | 24 | 32 => 4,
            bits => return Err(Refusal::Bits(bits)),
        };
        if format.channels == 0 {
            return Err(Refusal::Channels(0));
        }
        Ok(Self { format, container })
    }

    pub fn format(&self) -> PcmFormat {
        self.format
    }

    pub fn frame_bytes(&self) -> usize {
        self.container * usize::from(self.format.channels)
    }

    /// One sample, MSB-aligned in 32 bits, in the output's container.
    fn sample(&self, sample: i32, out: &mut Vec<u8>) {
        if self.container == 2 {
            out.extend_from_slice(&((sample >> 16) as i16).to_le_bytes());
        } else {
            let mask = (!0u32 << (32 - u32::from(self.format.bits))) as i32;
            out.extend_from_slice(&(sample & mask).to_le_bytes());
        }
    }

    /// Append `frames` in the output's layout.
    pub fn encode(&self, frames: &[[i32; CHANNELS]], out: &mut Vec<u8>) {
        out.reserve(frames.len() * self.frame_bytes());
        let channels = usize::from(self.format.channels);
        for &[left, right] in frames {
            if channels == 1 {
                self.sample((left >> 1) + (right >> 1), out);
                continue;
            }
            self.sample(left, out);
            self.sample(right, out);
            for _ in 2..channels {
                self.sample(0, out);
            }
        }
    }
}

/// A host device that plays PCM at its own pace: an HD Audio stream's
/// cyclic buffer, or a USB audio sink.
pub trait HostOutput {
    /// What it plays; [`Encoder::new`] decides whether the guest's sound
    /// can go to it.
    fn format(&self) -> PcmFormat;
    /// Frames written and not yet played. Also each turn's look
    /// ([`Router::service`]): a cyclic buffer zeroes what it played here, so
    /// it plays silence, never old sound, once nothing is written.
    fn queued(&mut self) -> Result<usize, String>;
    /// Queue whole frames of PCM in [`HostOutput::format`].
    fn write(&mut self, pcm: &[u8]) -> Result<(), String>;
    /// What it is, for the log: `codec=10ec0256 pin=0x14`.
    fn describe(&self) -> String;
}

/// What the router did since it was made, in stereo frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Frames written to the host output.
    pub played: u64,
    /// Frames dropped: past the high mark, or with no output to take them.
    pub dropped: u64,
    /// Times the output ran dry, or below the low mark with the frames in
    /// hand, while the guest streamed.
    pub underruns: u64,
    /// Silence written for those underruns; what goes before a stream's
    /// first frames is not counted.
    pub silence: u64,
}

enum Route {
    /// No output: the frames are dropped.
    Dropping,
    Playing {
        output: Box<dyn HostOutput>,
        encoder: Encoder,
        /// The guest's stream has played since it last stopped: an empty
        /// output is an underrun, not a start.
        started: bool,
    },
}

/// The guest's frames to a host output, or nowhere.
pub struct Router {
    route: Route,
    counters: Counters,
    /// Lines for the boot log, each said once, taken by [`Router::lines`].
    lines: Vec<String>,
    scratch: Vec<u8>,
}

/// The line for an output the frames go to.
fn output_line(output: &dyn HostOutput) -> String {
    let format = output.format();
    format!(
        "AUDIO host output {} rate={} bits={} channels={}\n",
        output.describe(),
        format.rate,
        format.bits,
        format.channels
    )
}

/// The line for frames that go nowhere, and why.
fn dropping_line(why: &str) -> String {
    format!("AUDIO host output none: {why}; the guest speaker's sound is dropped\n")
}

/// Why no host output took the guest's sound, by how many host HD Audio
/// controllers the probe attached.
pub fn no_output(hda_controllers: usize) -> String {
    match hda_controllers {
        0 => String::from(
            "no host HD Audio controller is attached (the HOST PCI and HD Audio native lines \
             say why)",
        ),
        n => format!(
            "{n} host HD Audio controller(s) attached, but no output was started on them \
             (the HOST HD AUDIO output line says why)"
        ),
    }
}

impl Router {
    /// A router to `output`, or, with `Err(why)`, to nowhere.
    pub fn new(output: Result<Box<dyn HostOutput>, String>) -> Self {
        let mut router = Self {
            route: Route::Dropping,
            counters: Counters::default(),
            lines: Vec::new(),
            scratch: Vec::new(),
        };
        match output {
            Err(why) => router.lines.push(dropping_line(&why)),
            Ok(output) => match Encoder::new(output.format()) {
                Ok(encoder) => {
                    router.lines.push(output_line(&*output));
                    router.route = Route::Playing {
                        output,
                        encoder,
                        started: false,
                    };
                }
                Err(refusal) => router.lines.push(dropping_line(&format!(
                    "{} refused, {refusal}",
                    output.describe()
                ))),
            },
        }
        router
    }

    /// Whether frames reach a host output.
    pub fn playing(&self) -> bool {
        matches!(self.route, Route::Playing { .. })
    }

    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// The lines to log since the last call.
    pub fn lines(&mut self) -> Vec<String> {
        core::mem::take(&mut self.lines)
    }

    /// The guest stopped streaming, and `frames` are the last it sent, or
    /// none: they go behind what the output holds without silence between,
    /// and the output may then drain without an underrun.
    pub fn finish(&mut self, frames: &[[i32; CHANNELS]]) {
        self.route(frames, true);
        if let Route::Playing { started, .. } = &mut self.route {
            *started = false;
        }
    }

    /// An output that failed stops the route, said once.
    fn fail(&mut self, why: &str) {
        let line = dropping_line(&format!("the host output failed: {why}"));
        self.lines.push(line);
        self.route = Route::Dropping;
    }

    /// Look at the output each service turn, frames or not, so what it
    /// played is cleared behind it ([`HostOutput::queued`]).
    pub fn service(&mut self) {
        let Route::Playing { output, .. } = &mut self.route else {
            return;
        };
        if let Err(why) = output.queued() {
            self.fail(&why);
        }
    }

    /// Frames the guest sent while it streams, to the output as far as it
    /// has room.
    pub fn play(&mut self, frames: &[[i32; CHANNELS]]) {
        self.route(frames, false);
    }

    /// `frames` to the output, the stream's `last` or with more to come.
    fn route(&mut self, frames: &[[i32; CHANNELS]], last: bool) {
        let Route::Playing {
            output,
            encoder,
            started,
        } = &mut self.route
        else {
            self.counters.dropped += frames.len() as u64;
            return;
        };
        if frames.is_empty() {
            return;
        }
        let queued = match output.queued() {
            Ok(queued) => queued,
            Err(why) => {
                self.counters.dropped += frames.len() as u64;
                self.fail(&why);
                return;
            }
        };
        self.scratch.clear();
        let in_hand = queued + frames.len();
        // An output whose drivers were busy answers its last count, which
        // can only be too high: that puts a refill off, never adds one.
        let underrun = *started && (queued == 0 || (!last && in_hand < LOW_FRAMES));
        let silence = if !last && (underrun || !*started) {
            REFILL_FRAMES.saturating_sub(in_hand)
        } else {
            0
        };
        if underrun {
            self.counters.underruns += 1;
            self.counters.silence += silence as u64;
        }
        *started = true;
        self.scratch.resize(silence * encoder.frame_bytes(), 0);
        let take = frames
            .len()
            .min(HIGH_FRAMES.saturating_sub(queued + silence));
        encoder.encode(&frames[..take], &mut self.scratch);
        if let Err(why) = output.write(&self.scratch) {
            self.counters.dropped += frames.len() as u64;
            self.fail(&why);
            return;
        }
        self.counters.played += take as u64;
        self.counters.dropped += (frames.len() - take) as u64;
    }

    /// The periodic counters line, with the guest speaker's own.
    pub fn report(&self, guest: &GuestCounters) -> String {
        let Counters {
            played,
            dropped,
            underruns,
            silence,
        } = self.counters;
        format!(
            "AUDIO frames played={played} dropped={dropped} underruns={underruns} \
             silence={silence} guest_received={} guest_overflowed={} guest_split_bytes={}\n",
            guest.received, guest.overflowed, guest.split
        )
    }
}

/// The guest's streaming setting, as the speaker's status reports it, for a
/// line at each start and stop.
#[derive(Default)]
pub struct Stream {
    bits: u8,
}

impl Stream {
    /// The line for a change to `bits` (0 while idle); `None` without one.
    pub fn observe(&mut self, bits: u8) -> Option<String> {
        let before = core::mem::replace(&mut self.bits, bits);
        match (before, bits) {
            (a, b) if a == b => None,
            (_, 0) => Some(String::from("AUDIO guest stream stopped\n")),
            (_, bits) => Some(format!(
                "AUDIO guest stream started bits={bits} rate={RATE} channels={CHANNELS}\n"
            )),
        }
    }
}

#[cfg(test)]
mod tests;
