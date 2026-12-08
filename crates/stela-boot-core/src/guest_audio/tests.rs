use super::*;
use alloc::rc::Rc;
use core::cell::RefCell;

const STEREO16: PcmFormat = PcmFormat {
    rate: 48_000,
    bits: 16,
    channels: 2,
};

/// What a fake output saw: the bytes written, and how many frames it still
/// holds, which a test drains to stand for the device playing.
#[derive(Default)]
struct Seen {
    bytes: Vec<u8>,
    queued: usize,
    /// Calls of `queued`: the router's looks.
    looks: usize,
    fail_queued: Option<String>,
    fail_write: Option<String>,
}

struct Fake {
    format: PcmFormat,
    seen: Rc<RefCell<Seen>>,
}

impl HostOutput for Fake {
    fn format(&self) -> PcmFormat {
        self.format
    }
    fn queued(&mut self) -> Result<usize, String> {
        let mut seen = self.seen.borrow_mut();
        seen.looks += 1;
        match &seen.fail_queued {
            Some(why) => Err(why.clone()),
            None => Ok(seen.queued),
        }
    }
    fn write(&mut self, pcm: &[u8]) -> Result<(), String> {
        let mut seen = self.seen.borrow_mut();
        if let Some(why) = &seen.fail_write {
            return Err(why.clone());
        }
        let frame = Encoder::new(self.format).unwrap().frame_bytes();
        assert_eq!(pcm.len() % frame, 0, "whole frames only");
        seen.bytes.extend_from_slice(pcm);
        seen.queued += pcm.len() / frame;
        Ok(())
    }
    fn describe(&self) -> String {
        String::from("codec=10ec0256 pin=0x14")
    }
}

fn routed(format: PcmFormat) -> (Router, Rc<RefCell<Seen>>) {
    let seen = Rc::new(RefCell::new(Seen::default()));
    let router = Router::new(Ok(Box::new(Fake {
        format,
        seen: seen.clone(),
    })));
    (router, seen)
}

/// Frames whose samples count up, MSB-aligned as the speaker keeps them.
fn frames(n: usize) -> Vec<[i32; 2]> {
    (0..n as i32)
        .map(|i| [(i + 1) << 16, -((i + 1) << 16)])
        .collect()
}

#[test]
fn frames_reach_the_output_in_order_in_its_format() {
    let (mut router, seen) = routed(STEREO16);
    assert_eq!(
        router.lines(),
        ["AUDIO host output codec=10ec0256 pin=0x14 rate=48000 bits=16 channels=2\n"]
    );
    assert!(router.playing());
    router.play(&frames(3));
    let expected: Vec<u8> = [1i16, -1, 2, -2, 3, -3]
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .collect();
    assert_eq!(seen.borrow().bytes, expected);
    assert_eq!(
        router.counters(),
        Counters {
            played: 3,
            ..Counters::default()
        }
    );
    // Nothing more to say until something changes.
    assert!(router.lines().is_empty());
}

#[test]
fn each_format_takes_the_samples_as_hda_carries_them() {
    let frame = [[0x1234_5678i32, -0x0123_4567]];
    let encoded = |bits, channels| {
        let encoder = Encoder::new(PcmFormat {
            rate: 48_000,
            bits,
            channels,
        })
        .unwrap();
        let mut out = Vec::new();
        encoder.encode(&frame, &mut out);
        assert_eq!(out.len(), encoder.frame_bytes());
        out
    };
    let words =
        |samples: &[i32]| -> Vec<u8> { samples.iter().flat_map(|s| s.to_le_bytes()).collect() };
    // 16-bit: the top half of each sample.
    assert_eq!(
        encoded(16, 2),
        [0x1234i16, (-0x0123_4567i32 >> 16) as i16]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<_>>()
    );
    // 20, 24, 32-bit: a 32-bit container, MSB-justified, low bits cleared.
    assert_eq!(encoded(24, 2), words(&[0x1234_5600, -0x0123_4567 & !0xff]));
    assert_eq!(encoded(20, 2), words(&[0x1234_5000, -0x0123_4567 & !0xfff]));
    assert_eq!(encoded(32, 2), words(&[0x1234_5678, -0x0123_4567]));
    // Mono: the average; more channels: the pair first, the rest silent.
    let mono = (0x1234_5678 >> 1) + (-0x0123_4567 >> 1);
    assert_eq!(encoded(32, 1), words(&[mono]));
    assert_eq!(encoded(32, 4), words(&[0x1234_5678, -0x0123_4567, 0, 0]));
}

#[test]
fn a_format_that_needs_converting_beyond_bits_and_channels_is_refused() {
    for (format, refusal) in [
        (
            PcmFormat {
                rate: 44_100,
                ..STEREO16
            },
            Refusal::Rate(44_100),
        ),
        (
            PcmFormat {
                bits: 8,
                ..STEREO16
            },
            Refusal::Bits(8),
        ),
        (
            PcmFormat {
                channels: 0,
                ..STEREO16
            },
            Refusal::Channels(0),
        ),
    ] {
        assert_eq!(Encoder::new(format), Err(refusal));
        let (mut router, seen) = routed(format);
        assert!(!router.playing());
        let lines = router.lines();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("AUDIO host output none: codec=10ec0256 pin=0x14 refused, "),
            "{}",
            lines[0]
        );
        // Refused, the frames are dropped and counted, never written.
        router.play(&frames(10));
        assert!(seen.borrow().bytes.is_empty());
        assert_eq!(router.counters().dropped, 10);
    }
    assert!(
        Refusal::Rate(44_100)
            .to_string()
            .contains("nothing converts the rate")
    );
}

/// No host output started: the guest keeps its speaker, its frames are
/// dropped and counted, and the boot log says why once.
#[test]
fn without_an_output_frames_are_dropped_and_why_said_once() {
    let mut router = Router::new(Err(no_output(0)));
    assert!(!router.playing());
    let lines = router.lines();
    assert_eq!(
        lines,
        [String::from(
            "AUDIO host output none: no host HD Audio controller is attached (the HOST PCI \
             and HD Audio native lines say why); the guest speaker's sound is dropped\n"
        )]
    );
    for _ in 0..5 {
        router.play(&frames(240));
    }
    assert!(router.lines().is_empty());
    assert_eq!(
        router.counters(),
        Counters {
            dropped: 1200,
            ..Counters::default()
        }
    );
    assert!(no_output(1).starts_with("1 host HD Audio controller(s) attached"));
    let guest = GuestCounters {
        received: 1300,
        overflowed: 100,
        split: 2,
    };
    assert_eq!(
        router.report(&guest),
        "AUDIO frames played=0 dropped=1200 underruns=0 guest_received=1300 \
         guest_overflowed=100 guest_split_bytes=2\n"
    );
}

#[test]
fn the_output_holds_at_most_the_high_mark_and_drops_the_rest() {
    let (mut router, seen) = routed(STEREO16);
    router.play(&frames(HIGH_FRAMES + 500));
    assert_eq!(seen.borrow().queued, HIGH_FRAMES);
    assert_eq!(router.counters().played, HIGH_FRAMES as u64);
    assert_eq!(router.counters().dropped, 500);
    // Full, the next frames are dropped until it plays some.
    router.play(&frames(10));
    assert_eq!(router.counters().dropped, 510);
    seen.borrow_mut().queued -= 100;
    router.play(&frames(150));
    assert_eq!(seen.borrow().queued, HIGH_FRAMES);
    assert_eq!(router.counters().played, HIGH_FRAMES as u64 + 100);
    assert_eq!(router.counters().underruns, 0);
}

#[test]
fn a_starved_output_is_topped_up_with_silence_and_counted() {
    let (mut router, seen) = routed(STEREO16);
    // The first frames start the stream: an empty output is no underrun.
    router.play(&frames(48));
    assert_eq!(router.counters().underruns, 0);
    // The device played everything before the next service.
    seen.borrow_mut().queued = 0;
    seen.borrow_mut().bytes.clear();
    router.play(&frames(48));
    let counters = router.counters();
    assert_eq!(
        (counters.underruns, counters.silence),
        (1, REFILL_FRAMES as u64)
    );
    let seen = seen.borrow();
    assert_eq!(seen.queued, REFILL_FRAMES + 48);
    // The silence goes before the frames.
    assert!(seen.bytes[..REFILL_FRAMES * 4].iter().all(|b| *b == 0));
    assert_eq!(&seen.bytes[REFILL_FRAMES * 4..][..4], &[1, 0, 0xff, 0xff]);
}

#[test]
fn a_guest_stream_that_stopped_starts_again_without_an_underrun() {
    let (mut router, seen) = routed(STEREO16);
    router.play(&frames(48));
    router.idle();
    seen.borrow_mut().queued = 0;
    router.play(&frames(48));
    assert_eq!(router.counters().underruns, 0);
}

#[test]
fn an_output_that_fails_stops_the_route_once() {
    for queued in [true, false] {
        let (mut router, seen) = routed(STEREO16);
        router.lines();
        router.play(&frames(4));
        let failure = Some(String::from("StreamDma { status: 8 }"));
        if queued {
            seen.borrow_mut().fail_queued = failure;
        } else {
            seen.borrow_mut().fail_write = failure;
        }
        router.play(&frames(6));
        assert!(!router.playing());
        assert_eq!(
            router.lines(),
            [String::from(
                "AUDIO host output none: the host output failed: StreamDma { status: 8 }; \
                 the guest speaker's sound is dropped\n"
            )]
        );
        router.play(&frames(5));
        assert!(router.lines().is_empty());
        assert_eq!(router.counters().played, 4);
        assert_eq!(router.counters().dropped, 11);
    }
}

#[test]
fn stream_lines_name_each_start_and_stop_once() {
    let mut stream = Stream::default();
    assert_eq!(stream.observe(0), None);
    assert_eq!(
        stream.observe(16).as_deref(),
        Some("AUDIO guest stream started bits=16 rate=48000 channels=2\n")
    );
    assert_eq!(stream.observe(16), None);
    assert_eq!(
        stream.observe(24).as_deref(),
        Some("AUDIO guest stream started bits=24 rate=48000 channels=2\n")
    );
    assert_eq!(
        stream.observe(0).as_deref(),
        Some("AUDIO guest stream stopped\n")
    );
}

/// Each service turn looks at the output, frames or not, so a cyclic
/// buffer clears what it played; a failed look stops the route once.
#[test]
fn each_turn_looks_at_the_output_and_a_failed_look_stops_the_route() {
    let (mut router, seen) = routed(STEREO16);
    router.lines();
    router.service();
    router.service();
    assert_eq!(seen.borrow().looks, 2);
    assert!(router.playing());
    seen.borrow_mut().fail_queued = Some(String::from("NeedsReset"));
    router.service();
    assert!(!router.playing());
    assert_eq!(
        router.lines(),
        [String::from(
            "AUDIO host output none: the host output failed: NeedsReset; the guest speaker's \
             sound is dropped\n"
        )]
    );
    router.service();
    assert_eq!(seen.borrow().looks, 3);
    assert!(router.lines().is_empty());
    // Without an output there is nothing to look at.
    let mut none = Router::new(Err(no_output(1)));
    none.service();
    assert!(!none.playing());
}
