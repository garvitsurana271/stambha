//! The guest's USB speaker (`--audio`, `stela_soc::usb::audio`) served each
//! turn: what macOS played into it since the last turn is taken from the
//! function and handed to the router (`stela_boot_core::guest_audio`),
//! which plays it on a host output or drops it, counted. The boot log says
//! once where the sound goes, names each start and stop of the guest's
//! stream, and gives the counters every report while they move.
//!
//! The host output is an HD Audio analog stream, or, with `--usb-audio`,
//! a USB audio interface the probe bound when one starts a stream before
//! them ([`start_usb_output`], `stela_boot_core::usb_audio_output`): with
//! `--audio` the probe
//! binds each HD Audio controller (the mount's cold grant retires its
//! original users, `stela_drivers::probe::native::hda`), and the device
//! start opens a live playback stream on the first that has a speaker,
//! line out or headphone route ([`start_hda_output`]). Its ring is written
//! ahead of the controller and cleared behind it in the loader's root
//! (`storage::RestoreRoot`), as the Bluetooth exchanges are; a turn the
//! host drivers' lock is busy keeps what the guest played for the next.
use super::{output, parallel, storage::RestoreRoot};
use alloc::{boxed::Box, format, string::String, vec, vec::Vec};
use core::{
    mem::ManuallyDrop,
    ptr,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};
use stela_boot_core::guest_audio::{self, HIGH_FRAMES, HostOutput, Router, Stream};
use stela_boot_core::usb_audio_output::{Playback, UsbOutput};
use stela_drivers::{
    audio::PcmFormat,
    probe::native::hda::{Host, Output, OutputError, OutputRole},
    usb::audio::{Error as UsbAudioError, Format, Progress, UsbAudio},
};
use stela_soc::usb::audio::{CHANNELS, Counters as GuestCounters, RING_FRAMES};

/// Host HD Audio controllers the probe attached, for the line that says
/// why the guest's sound is dropped.
static HDA_CONTROLLERS: AtomicUsize = AtomicUsize::new(0);

/// The probe attached `count` HD Audio controllers.
pub(super) fn hda_controllers(count: usize) {
    HDA_CONTROLLERS.store(count, Ordering::Relaxed);
}

/// The output the device start opened, or why none, for the guest's
/// service to take ([`GuestAudio::new`]).
static HOST_OUTPUT: AtomicPtr<Result<Box<dyn HostOutput>, String>> =
    AtomicPtr::new(ptr::null_mut());

/// With `--audio`, during the device start in the loader's root `root`:
/// take the first of `hosts` that starts an analog output, logging each
/// attempt, and keep it for the guest's service.
pub(super) fn start_hda_output(hosts: &mut Vec<Host>, root: u64) {
    let mut why = guest_audio::no_output(hosts.len());
    for index in 0..hosts.len() {
        let host = &mut hosts[index];
        match host.start_output() {
            Ok(started) => {
                output::arguments(format_args!(
                    "HOST HD AUDIO {} output: codec {} {:08x} {} pin {:#04x} converter {:#04x} \
                     rate={} bits={} channels={} ring_bytes={}\n",
                    host.location,
                    started.codec,
                    started.vendor_id,
                    role(started.role),
                    started.pin,
                    started.converter,
                    started.format.rate,
                    started.format.bits,
                    started.format.channels,
                    started.ring_bytes,
                ));
                let host = hosts.remove(index);
                let frame = frame_bytes(started.format);
                keep(Ok(Box::new(HdaOutput {
                    host,
                    output: started,
                    root,
                    frame,
                    queued: 0,
                    pending: Vec::new(),
                })));
                return;
            }
            Err(error) => {
                output::arguments(format_args!(
                    "HOST HD AUDIO {} output: none: {error:?}\n",
                    host.location
                ));
                // A DSP-mode controller without an analog codec: its
                // speakers need the DSP.
                if host.dsp_class.is_some() && matches!(error, OutputError::NoAnalogOutput) {
                    output::arguments(format_args!(
                        "{}",
                        stela_drivers::probe::native::hda::dsp_no_output_line(&host.location)
                    ));
                }
                why = format!("{} has no output for the guest: {error:?}", host.location);
            }
        }
    }
    keep(Err(why));
}

/// With `--audio`, during the device start in the loader's root `root`:
/// start the first of the USB audio functions the probe bound that plays
/// the guest's sound, logging each attempt, and keep it for the guest's
/// service. Whether one started; without one the HD Audio controllers are
/// tried ([`start_hda_output`]).
pub(super) fn start_usb_output(functions: &mut Vec<UsbAudio>, root: u64) -> bool {
    let mut index = 0;
    while !functions.is_empty() {
        let device = functions.remove(0);
        let interface = device.binding().graph.control_interface;
        let location = format!("function {index} interface {interface}");
        index += 1;
        let device = RootedUsb {
            device: ManuallyDrop::new(device),
            root,
            // The device start runs in the root already.
            direct: true,
        };
        match UsbOutput::start(device, &location) {
            Ok(mut started) => {
                started.device_mut().direct = false;
                let format = started.format();
                output::arguments(format_args!(
                    "HOST USB AUDIO {location} output: {} rate={} bits={} channels={}\n",
                    started.describe(),
                    format.rate,
                    format.bits,
                    format.channels,
                ));
                keep(Ok(Box::new(started)));
                return true;
            }
            // The function is dropped, which stops it.
            Err(why) => output::arguments(format_args!(
                "HOST USB AUDIO {location} output: none: {why}\n"
            )),
        }
    }
    false
}

/// A USB audio function reached through the loader's root `root`, as its
/// controller's registers and DMA are: each call enters it, and answers
/// `None` when another processor holds the host drivers. `direct` calls it
/// as it is, for the device start, which runs in the root. Dropping it
/// stops the function there too ([`Drop`]).
struct RootedUsb {
    device: ManuallyDrop<UsbAudio>,
    root: u64,
    direct: bool,
}

impl RootedUsb {
    fn call<R>(&mut self, f: impl FnOnce(&mut UsbAudio) -> R) -> Option<R> {
        if self.direct {
            return Some(f(&mut self.device));
        }
        // SAFETY: the loader root `storage::open` captured, which maps the
        // controller's registers and DMA pages for the whole run.
        let _root = unsafe { RestoreRoot::try_enter(self.root) }?;
        Some(f(&mut self.device))
    }
}

/// How long a failed function's drop waits for the host drivers' lock, in
/// microseconds.
const DROP_WAIT_MICROS: u64 = 1_000;

impl Drop for RootedUsb {
    /// The router drops a function that failed, such as an unplugged one,
    /// in a service turn's own root. Its drop stops it once more, on its
    /// controller, so the loader's root is entered for it. One whose lock
    /// stays busy past [`DROP_WAIT_MICROS`] is kept for the boot as it is:
    /// its stream runs dry, and its DMA memory is never given back anyway.
    fn drop(&mut self) {
        let root = if self.direct {
            None
        } else {
            // SAFETY: as in `call`.
            let entered = unsafe { RestoreRoot::enter_within(self.root, DROP_WAIT_MICROS) };
            if entered.is_none() {
                return;
            }
            entered
        };
        // SAFETY: dropped once, here, and not used after.
        unsafe { ManuallyDrop::drop(&mut self.device) };
        drop(root);
    }
}

impl Playback for RootedUsb {
    fn formats(&self) -> Vec<Format> {
        self.device.binding().formats.clone()
    }
    fn start(&mut self, index: usize, rate: u32, pcm: &[u8]) -> Option<Result<(), UsbAudioError>> {
        self.call(|device| device.start_playback(index, rate, pcm, false))
    }
    fn poll(&mut self) -> Option<Result<Progress, UsbAudioError>> {
        self.call(|device| device.poll())
    }
    fn write(&mut self, pcm: &[u8]) -> Option<Result<(), UsbAudioError>> {
        self.call(|device| device.write_playback(pcm))
    }
}

fn keep(output: Result<Box<dyn HostOutput>, String>) {
    let previous = HOST_OUTPUT.swap(Box::into_raw(Box::new(output)), Ordering::AcqRel);
    if !previous.is_null() {
        // SAFETY: only `keep` stores, from `Box::into_raw`, and only
        // `GuestAudio::new` takes, by swapping in null.
        drop(unsafe { Box::from_raw(previous) });
    }
}

fn role(role: OutputRole) -> &'static str {
    match role {
        OutputRole::Speaker => "speaker",
        OutputRole::LineOut => "line out",
        OutputRole::Headphone => "headphone",
    }
}

/// Bytes of one frame in `format`'s HD Audio containers.
fn frame_bytes(format: PcmFormat) -> usize {
    usize::from(format.channels) * if format.bits == 16 { 2 } else { 4 }
}

/// An HD Audio analog stream as the router's host output.
struct HdaOutput {
    host: Host,
    output: Output,
    /// The loader root its registers and DMA pages are reached through.
    root: u64,
    frame: usize,
    /// Frames the ring held at the last look.
    queued: usize,
    /// PCM the guest played in a turn the host drivers' lock was busy, at
    /// most the router's high mark.
    pending: Vec<u8>,
}

impl HdaOutput {
    /// In the loader's root: look at the ring, then write what waits.
    fn exchange(&mut self) -> Option<Result<(), String>> {
        // SAFETY: the loader root `storage::open` captured, which maps the
        // controller's registers and DMA pages for the whole run.
        let _root = unsafe { RestoreRoot::try_enter(self.root) }?;
        Some((|| {
            let status = self
                .host
                .output_status(&self.output)
                .map_err(|error| format!("{error:?}"))?;
            let mut queued = status.queued_bytes;
            if !self.pending.is_empty() {
                let written = self
                    .host
                    .output_write(&self.output, &self.pending)
                    .map_err(|error| format!("{error:?}"))?;
                queued += written;
                // What did not fit is dropped: the ring is fuller than the
                // router keeps it.
                self.pending.clear();
            }
            self.queued = queued / self.frame;
            Ok(())
        })())
    }
}

impl HostOutput for HdaOutput {
    fn format(&self) -> PcmFormat {
        self.output.format
    }

    fn queued(&mut self) -> Result<usize, String> {
        if let Some(result) = self.exchange() {
            result?;
        }
        Ok(self.queued + self.pending.len() / self.frame)
    }

    fn write(&mut self, pcm: &[u8]) -> Result<(), String> {
        let room = HIGH_FRAMES * self.frame - self.pending.len().min(HIGH_FRAMES * self.frame);
        self.pending
            .extend_from_slice(&pcm[..pcm.len().min(room) / self.frame * self.frame]);
        match self.exchange() {
            Some(result) => result,
            None => Ok(()),
        }
    }

    fn describe(&self) -> String {
        let output = &self.output;
        format!(
            "hda={} codec={:08x} {}={:#04x} converter={:#04x}",
            self.host.location,
            output.vendor_id,
            role(output.role).replace(' ', "_"),
            output.pin,
            output.converter
        )
    }
}

/// The least time between two takes from the speaker, in milliseconds: the
/// function asks for a service once 5 ms arrived.
const TAKE_MILLIS: u64 = 5;

pub(super) struct GuestAudio {
    router: Router,
    stream: Stream,
    /// The corrected count at the last take.
    taken: u64,
    /// What the last report said, to say nothing while nothing moves.
    reported: (guest_audio::Counters, GuestCounters),
    guest: GuestCounters,
    frames: Vec<[i32; CHANNELS]>,
}

impl GuestAudio {
    /// The service of a boot that cabled the speaker.
    pub(super) fn new() -> Self {
        let kept = HOST_OUTPUT.swap(ptr::null_mut(), Ordering::AcqRel);
        let output: Result<Box<dyn HostOutput>, String> = if kept.is_null() {
            Err(guest_audio::no_output(
                HDA_CONTROLLERS.load(Ordering::Relaxed),
            ))
        } else {
            // SAFETY: `keep` stored it from `Box::into_raw`; the swap above
            // took it, once.
            *unsafe { Box::from_raw(kept) }
        };
        let mut audio = Self {
            router: Router::new(output),
            stream: Stream::default(),
            taken: 0,
            reported: Default::default(),
            guest: GuestCounters::default(),
            frames: vec![[0; CHANNELS]; RING_FRAMES],
        };
        audio.log();
        audio
    }

    fn log(&mut self) {
        for line in self.router.lines() {
            output::arguments(format_args!("{line}"));
        }
    }

    /// Take what the guest played and route it, at most every
    /// [`TAKE_MILLIS`]; `stamp` is the turn's corrected count.
    pub(super) fn serve(&mut self, devices: &parallel::Board, stamp: u64) {
        let millis = super::host::COUNTER_HZ / 1000;
        if stamp.wrapping_sub(self.taken) < millis * TAKE_MILLIS {
            return;
        }
        self.taken = stamp;
        let frames = &mut self.frames;
        let (status, taken) = devices.with(|devices| {
            let status = devices.audio_status();
            (status, devices.audio_take(frames))
        });
        let Some((status, _)) = status else {
            return;
        };
        self.guest = status.counters;
        if let Some(line) = self.stream.observe(status.bits) {
            output::arguments(format_args!("{line}"));
        }
        let frames = &self.frames[..taken];
        if status.bits == 0 {
            // The stream's last frames, sent before it stopped.
            self.router.finish(frames);
        } else {
            self.router.play(frames);
        }
        // What the output played is cleared behind it, frames or not.
        self.router.service();
        self.log();
    }

    /// The counters line, when they moved since the last.
    pub(super) fn report(&mut self) {
        let now = (self.router.counters(), self.guest);
        if now == self.reported {
            return;
        }
        self.reported = now;
        output::arguments(format_args!("{}", self.router.report(&self.guest)));
    }
}
