//! A host USB audio interface as the guest's sound output (`--audio`): the
//! router ([`crate::guest_audio`]) writes the guest's frames to it as it
//! writes them to an HD Audio stream, through [`HostOutput`].
//!
//! The interface is one the USB probe bound as a UAC1/UAC2/UAC3 function
//! (`stela_drivers::usb::audio::UsbAudio`), such as a Steinberg IXO12. Its
//! playback format is chosen from its descriptors ([`choose`]): the
//! router's 48 kHz, Type I PCM in 2- or 4-byte subslots, two channels first,
//! then the wider subslot. A 3-byte subslot has no container the router
//! fills, so such a format is passed over.
//!
//! A USB stream, unlike an HD Audio ring, plays only what it is given: a
//! continuous stream whose queue runs dry fails with an underrun
//! (`Error::Underrun`). So the output keeps at least [`KEEP_FRAMES`] queued
//! with silence while the guest is quiet, and a stream that underran anyway
//! (a host service turn late past the queue), or whose explicit feedback
//! went stale over such a gap (`Error::Feedback`), is started again on
//! silence, counted ([`UsbOutput::restarts`]), rather than failing the route.
//!
//! The device's calls may find the host drivers busy on another processor
//! ([`Playback`] answers `None` then): the output keeps what the router
//! wrote, at most [`HIGH_FRAMES`], and the last count it read, for the next
//! turn.
use crate::guest_audio::{HIGH_FRAMES, HostOutput, REFILL_FRAMES};
use alloc::{format, string::String, vec, vec::Vec};
use stela_drivers::audio::{Direction, PcmFormat};
use stela_drivers::usb::audio::{Error, Format, Progress, UsbAudio};
use stela_soc::usb::audio::RATE;

/// Frames per millisecond at the router's rate.
const MS: usize = RATE as usize / 1000;
/// The least a quiet stream holds: 24 ms of silence, so a service turn up
/// to that late still finds frames queued.
pub const KEEP_FRAMES: usize = 24 * MS;

/// What the output asks of a USB audio function. `None` from a call means
/// the host drivers were busy and nothing was done.
pub trait Playback {
    /// The function's formats, as its descriptors list them.
    fn formats(&self) -> Vec<Format>;
    /// Start continuous playback of format `index` at `rate` with `pcm`.
    fn start(&mut self, index: usize, rate: u32, pcm: &[u8]) -> Option<Result<(), Error>>;
    /// Serve the stream and read its progress.
    fn poll(&mut self) -> Option<Result<Progress, Error>>;
    /// Queue PCM in the started format.
    fn write(&mut self, pcm: &[u8]) -> Option<Result<(), Error>>;
}

/// The function bound by the probe, called where its controller is
/// reachable; [`Playback`]'s callers that may find the drivers busy wrap it.
impl Playback for UsbAudio {
    fn formats(&self) -> Vec<Format> {
        self.binding().formats.clone()
    }
    fn start(&mut self, index: usize, rate: u32, pcm: &[u8]) -> Option<Result<(), Error>> {
        Some(self.start_playback(index, rate, pcm, false))
    }
    fn poll(&mut self) -> Option<Result<Progress, Error>> {
        Some(UsbAudio::poll(self))
    }
    fn write(&mut self, pcm: &[u8]) -> Option<Result<(), Error>> {
        Some(self.write_playback(pcm))
    }
}

/// The playback format the output takes from `formats`: its index there,
/// the router's format for it and its subslot; `Err` says why none fits.
pub fn choose(formats: &[Format]) -> Result<(usize, PcmFormat), &'static str> {
    let mut best: Option<(usize, PcmFormat, (bool, u8))> = None;
    let mut any_playback = false;
    for (index, f) in formats.iter().enumerate() {
        if f.direction != Direction::Playback {
            continue;
        }
        any_playback = true;
        let bits = match (f.subslot, f.bits) {
            (2, _) => 16,
            (4, 20 | 24 | 32) => f.bits,
            (4, _) => 32,
            _ => continue,
        };
        if f.channels == 0 {
            continue;
        }
        let rank = (f.channels == 2, f.subslot);
        if best.as_ref().is_none_or(|(_, _, held)| rank > *held) {
            let format = PcmFormat {
                rate: RATE,
                bits,
                channels: f.channels,
            };
            best = Some((index, format, rank));
        }
    }
    match best {
        Some((index, format, _)) => Ok((index, format)),
        None if any_playback => Err("no playback format in 2- or 4-byte subslots"),
        None => Err("no playback format"),
    }
}

/// A USB audio function's stream as the router's host output.
pub struct UsbOutput<P: Playback> {
    device: P,
    location: String,
    index: usize,
    format: PcmFormat,
    subslot: u8,
    frame: usize,
    /// Frames queued at the last look.
    queued: usize,
    /// PCM the router wrote while the drivers were busy.
    pending: Vec<u8>,
    restarts: u64,
    /// Whether the stream runs: false after a restart the drivers put off,
    /// until a later look starts it.
    running: bool,
}

impl<P: Playback> UsbOutput<P> {
    /// Choose `device`'s format and start it on [`REFILL_FRAMES`] of
    /// silence; `Err` says why it cannot play the guest's sound.
    pub fn start(mut device: P, location: &str) -> Result<Self, String> {
        let formats = device.formats();
        let (index, format) = choose(&formats).map_err(String::from)?;
        let subslot = formats[index].subslot;
        let frame = usize::from(subslot) * usize::from(format.channels);
        let silence = vec![0; REFILL_FRAMES * frame];
        match device.start(index, RATE, &silence) {
            Some(Ok(())) => {}
            Some(Err(error)) => return Err(format!("start refused: {error:?}")),
            None => return Err(String::from("the host drivers were busy at its start")),
        }
        Ok(Self {
            device,
            location: String::from(location),
            index,
            format,
            subslot,
            frame,
            queued: REFILL_FRAMES,
            pending: Vec::new(),
            restarts: 0,
            running: true,
        })
    }

    /// Times an underrun started the stream again.
    pub fn restarts(&self) -> u64 {
        self.restarts
    }

    /// The function, for its owner's settings.
    pub fn device_mut(&mut self) -> &mut P {
        &mut self.device
    }

    /// Start the stream again on silence after an underrun, or after a
    /// stop the function reported.
    fn restart(&mut self) -> Result<(), String> {
        if self.running {
            self.restarts += 1;
        }
        self.pending.clear();
        let silence = vec![0; REFILL_FRAMES * self.frame];
        match self.device.start(self.index, RATE, &silence) {
            Some(Ok(())) => {
                self.queued = REFILL_FRAMES;
                self.running = true;
                Ok(())
            }
            Some(Err(error)) => Err(format!("restart after an underrun refused: {error:?}")),
            // Started at a later turn: nothing is written to a stream that
            // does not run (it would answer NotRunning), and the next look
            // tries again.
            None => {
                self.queued = 0;
                self.running = false;
                Ok(())
            }
        }
    }

    /// Serve the stream: its progress, an underrun's restart, what waited
    /// for the drivers, and silence to [`KEEP_FRAMES`].
    fn look(&mut self) -> Result<(), String> {
        if !self.running {
            return self.restart();
        }
        let progress = match self.device.poll() {
            None => return Ok(()),
            Some(Ok(progress)) => progress,
            Some(Err(Error::Underrun | Error::NotRunning | Error::Feedback)) => {
                return self.restart();
            }
            Some(Err(error)) => return Err(format!("{error:?}")),
        };
        self.queued = progress.playback_backlog_bytes / self.frame;
        if !self.pending.is_empty() {
            let pending = core::mem::take(&mut self.pending);
            match self.device.write(&pending) {
                None => self.pending = pending,
                Some(Ok(())) => self.queued += pending.len() / self.frame,
                // A queue fuller than the router keeps it: what did not fit
                // is dropped.
                Some(Err(Error::Overrun)) => {}
                // The stream stopped between the poll and the write (an
                // underrun the write found): it starts again on silence.
                Some(Err(Error::Underrun | Error::NotRunning | Error::Feedback)) => {
                    return self.restart();
                }
                Some(Err(error)) => return Err(format!("{error:?}")),
            }
        }
        if self.queued < KEEP_FRAMES {
            let silence = vec![0; (KEEP_FRAMES - self.queued) * self.frame];
            match self.device.write(&silence) {
                Some(Ok(())) => self.queued = KEEP_FRAMES,
                None | Some(Err(Error::Overrun)) => {}
                Some(Err(Error::Underrun | Error::NotRunning | Error::Feedback)) => {
                    return self.restart();
                }
                Some(Err(error)) => return Err(format!("{error:?}")),
            }
        }
        Ok(())
    }
}

impl<P: Playback> HostOutput for UsbOutput<P> {
    fn format(&self) -> PcmFormat {
        self.format
    }

    fn queued(&mut self) -> Result<usize, String> {
        self.look()?;
        Ok(self.queued + self.pending.len() / self.frame)
    }

    fn write(&mut self, pcm: &[u8]) -> Result<(), String> {
        let room = (HIGH_FRAMES * self.frame).saturating_sub(self.pending.len());
        let take = pcm.len().min(room) / self.frame * self.frame;
        self.pending.extend_from_slice(&pcm[..take]);
        self.look()
    }

    fn describe(&self) -> String {
        format!(
            "usb={} format={} subslot={} restarts={}",
            self.location, self.index, self.subslot, self.restarts
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stela_drivers::usb::audio::Sync;
    use stela_drivers::usb::descriptor::Endpoint;

    fn format(direction: Direction, channels: u8, subslot: u8, bits: u8) -> Format {
        Format {
            cluster_id: None,
            power_domain: None,
            endpoint_rates: None,
            interface: 1,
            alternate: 1,
            terminal: 0x20,
            clock: 0x10,
            direction,
            channels,
            subslot,
            bits,
            channel_config: 3,
            data: Endpoint {
                address: 2,
                attributes: 5,
                max_packet: 200,
                interval: 1,
                companion: None,
            },
            sync: Sync::Adaptive,
            service_microframes: 1,
            max_bytes: 200,
            fill_max: false,
            pitch: None,
        }
    }

    /// The IXO12's formats: 32-bit stereo playback and capture.
    fn ixo12() -> Vec<Format> {
        vec![
            format(Direction::Playback, 2, 4, 32),
            format(Direction::Capture, 2, 4, 32),
        ]
    }

    /// A function that plays nothing by itself: polls drain `played`
    /// bytes, and each answer can be set.
    #[derive(Default)]
    struct Fake {
        formats: Vec<Format>,
        started: Vec<(usize, u32, usize)>,
        backlog: usize,
        written: Vec<u8>,
        played: usize,
        busy: bool,
        fail: Option<Error>,
        refuse_start: bool,
        /// Stopped by a failure until the next start, as a stream whose
        /// playback ended answers a write NotRunning.
        stopped: bool,
    }

    impl Playback for Fake {
        fn formats(&self) -> Vec<Format> {
            self.formats.clone()
        }
        fn start(&mut self, index: usize, rate: u32, pcm: &[u8]) -> Option<Result<(), Error>> {
            if self.busy {
                return None;
            }
            if self.refuse_start {
                return Some(Err(Error::RateUnsupported));
            }
            self.started.push((index, rate, pcm.len()));
            self.backlog = pcm.len();
            self.stopped = false;
            Some(Ok(()))
        }
        fn poll(&mut self) -> Option<Result<Progress, Error>> {
            if self.busy {
                return None;
            }
            if let Some(error) = self.fail.take() {
                self.backlog = 0;
                self.stopped = true;
                return Some(Err(error));
            }
            self.backlog = self.backlog.saturating_sub(self.played);
            Some(Ok(Progress {
                playback_backlog_bytes: self.backlog,
                ..Progress::default()
            }))
        }
        fn write(&mut self, pcm: &[u8]) -> Option<Result<(), Error>> {
            if self.busy {
                return None;
            }
            if self.stopped {
                return Some(Err(Error::NotRunning));
            }
            self.backlog += pcm.len();
            self.written.extend_from_slice(pcm);
            Some(Ok(()))
        }
    }

    const FRAME: usize = 8;

    #[test]
    fn the_ixo12_plays_32_bit_stereo_at_48_khz() {
        assert_eq!(
            choose(&ixo12()),
            Ok((
                0,
                PcmFormat {
                    rate: 48_000,
                    bits: 32,
                    channels: 2
                }
            ))
        );
        let output = UsbOutput::start(
            Fake {
                formats: ixo12(),
                ..Fake::default()
            },
            "xhci 0000:10:00.4 port 2",
        )
        .unwrap();
        assert_eq!(output.device.started, [(0, 48_000, REFILL_FRAMES * FRAME)]);
        assert!(
            output
                .describe()
                .starts_with("usb=xhci 0000:10:00.4 port 2")
        );
        // The router takes it.
        assert!(crate::guest_audio::Encoder::new(output.format()).is_ok());
    }

    #[test]
    fn stereo_and_the_wider_subslot_win_and_three_byte_subslots_are_passed_over() {
        let formats = vec![
            format(Direction::Capture, 2, 4, 24),
            format(Direction::Playback, 2, 3, 24),
            format(Direction::Playback, 8, 4, 24),
            format(Direction::Playback, 2, 2, 16),
            format(Direction::Playback, 2, 4, 24),
        ];
        assert_eq!(choose(&formats).unwrap().0, 4);
        assert_eq!(
            choose(&[format(Direction::Playback, 2, 3, 24)]),
            Err("no playback format in 2- or 4-byte subslots")
        );
        assert_eq!(
            choose(&[format(Direction::Capture, 2, 4, 24)]),
            Err("no playback format")
        );
    }

    #[test]
    fn a_quiet_stream_is_kept_fed_and_guest_frames_queue_behind_it() {
        let mut output = UsbOutput::start(
            Fake {
                formats: ixo12(),
                played: 30 * MS * FRAME,
                ..Fake::default()
            },
            "usb",
        )
        .unwrap();
        // 60 ms of silence, 30 ms played: 30 ms left, above the floor.
        assert_eq!(output.queued().unwrap(), 30 * MS);
        // Another 30 ms played: topped up to the floor.
        assert_eq!(output.queued().unwrap(), KEEP_FRAMES);
        assert_eq!(output.device.written, vec![0; KEEP_FRAMES * FRAME]);
        // The router's frames go in behind it while it plays nothing more.
        output.device.played = 0;
        output.write(&[7; 10 * MS * FRAME]).unwrap();
        assert!(output.device.written.ends_with(&[7; 10 * MS * FRAME]));
    }

    #[test]
    fn an_underrun_restarts_the_stream_on_silence() {
        let mut output = UsbOutput::start(
            Fake {
                formats: ixo12(),
                ..Fake::default()
            },
            "usb",
        )
        .unwrap();
        output.device.fail = Some(Error::Underrun);
        assert_eq!(output.queued().unwrap(), REFILL_FRAMES);
        assert_eq!(output.restarts(), 1);
        assert_eq!(output.device.started.len(), 2);
        assert!(output.describe().ends_with("restarts=1"));
        // Stale explicit feedback after a long gap restarts it as well.
        output.device.fail = Some(Error::Feedback);
        assert_eq!(output.queued().unwrap(), REFILL_FRAMES);
        assert_eq!(output.restarts(), 2);
        // Any other failure stops the route.
        output.device.fail = Some(Error::Poisoned);
        assert_eq!(output.queued(), Err(String::from("Poisoned")));
    }

    /// 0.6.5 test of 2026-12-11: an underrun whose restart found the
    /// drivers busy, then a write to the stopped stream, failed the route
    /// ("the host output failed: NotRunning") and every later frame was
    /// dropped. The restart is tried again instead, and nothing is written
    /// to a stream that does not run.
    #[test]
    fn a_restart_the_drivers_put_off_is_tried_again_and_never_fails_the_route() {
        let mut output = UsbOutput::start(
            Fake {
                formats: ixo12(),
                ..Fake::default()
            },
            "usb",
        )
        .unwrap();
        // An underrun stopped the stream, and its restart found the
        // drivers busy.
        output.device.stopped = true;
        output.device.backlog = 0;
        output.device.busy = true;
        assert_eq!(output.restart(), Ok(()));
        assert!(!output.running);
        output.device.busy = false;
        // The next turn starts it again and writes the guest's frames.
        output.write(&[1; 4 * FRAME]).unwrap();
        assert!(output.running);
        assert_eq!(output.device.started.len(), 2);
        output.write(&[1; 4 * FRAME]).unwrap();
        assert!(output.device.written.ends_with(&[1; 4 * FRAME]));
        assert_eq!(output.restarts(), 1);
    }

    #[test]
    fn a_write_that_finds_the_stream_stopped_restarts_it() {
        let mut output = UsbOutput::start(
            Fake {
                formats: ixo12(),
                ..Fake::default()
            },
            "usb",
        )
        .unwrap();
        // Stopped after the poll, before the write.
        output.device.stopped = true;
        output.write(&[2; 4 * FRAME]).unwrap();
        assert_eq!(output.restarts(), 1);
        assert_eq!(output.device.started.len(), 2);
        assert!(output.running);
    }

    #[test]
    fn busy_drivers_keep_what_was_written_for_a_later_turn() {
        let mut output = UsbOutput::start(
            Fake {
                formats: ixo12(),
                ..Fake::default()
            },
            "usb",
        )
        .unwrap();
        output.device.busy = true;
        output.write(&[3; 5 * MS * FRAME]).unwrap();
        assert_eq!(output.queued().unwrap(), REFILL_FRAMES + 5 * MS);
        assert!(output.device.written.is_empty());
        output.device.busy = false;
        output.queued().unwrap();
        assert_eq!(output.device.written, vec![3; 5 * MS * FRAME]);
        // What waits is bounded by the router's high mark.
        output.device.busy = true;
        output.write(&vec![1; 2 * HIGH_FRAMES * FRAME]).unwrap();
        assert_eq!(output.pending.len(), HIGH_FRAMES * FRAME);
    }

    #[test]
    fn a_refused_start_is_no_output() {
        let refused = UsbOutput::start(
            Fake {
                formats: ixo12(),
                refuse_start: true,
                ..Fake::default()
            },
            "usb",
        );
        assert_eq!(
            refused.err().as_deref(),
            Some("start refused: RateUnsupported")
        );
    }
}
