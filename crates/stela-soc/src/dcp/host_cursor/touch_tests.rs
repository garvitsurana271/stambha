//! Touch sequences as a precision touchpad sends them (a frame each 7 ms),
//! through [`Pointer::convert`] and the guest trackpad's own report encoder,
//! read back by a model of what macOS makes of them: which contacts lived
//! and moved how far, and which read as taps.
use super::*;
use crate::usb::trackpad::report::{self, Encoder, Mapping};
use alloc::{boxed::Box, vec, vec::Vec};
use stela_drivers::input::multitouch::{Finger, Frame, Surface};

const HZ: u64 = 1_000_000_000;
const STEP: u64 = 7_000;

/// A contact, where it starts and its travel a frame, in micrometres.
type Glide = (u8, (i64, i64), (i64, i64));

#[derive(Clone, Debug)]
struct Path {
    id: u8,
    from: (i32, i32),
    most: i32,
    began: u32,
    ended: Option<u32>,
}

/// The guest: the trackpad's contacts by its own reports, and the tablet.
struct Guest {
    encoder: Encoder,
    map: Mapping,
    paths: Vec<Path>,
    down: usize,
    most_down: usize,
    button: Vec<bool>,
    tablet: Vec<u8>,
    last_ms: u32,
}

impl Guest {
    fn new() -> Self {
        Self {
            encoder: Encoder::new(),
            map: Mapping::mt2(Surface {
                width_um: 126_900,
                height_um: 82_000,
            }),
            paths: Vec::new(),
            down: 0,
            most_down: 0,
            button: Vec::new(),
            tablet: Vec::new(),
            last_ms: 0,
        }
    }

    fn take(&mut self, inputs: &[Input]) {
        for input in inputs {
            match input {
                Input::Buttons(held) => self.tablet.push(*held),
                Input::Touch(frame) => {
                    let mut bytes = Vec::new();
                    self.encoder.encode(frame, &self.map, &mut bytes);
                    self.report(&bytes);
                }
                _ => {}
            }
        }
    }

    fn report(&mut self, bytes: &[u8]) {
        let ms = u32::from(bytes[9]) >> 3 | u32::from(bytes[10]) << 5 | u32::from(bytes[11]) << 13;
        assert!(
            ms >= self.last_ms,
            "time ran back: {} to {ms}",
            self.last_ms
        );
        self.last_ms = ms;
        let button = bytes[1] & 1 != 0;
        if self.button.last().copied().unwrap_or(false) != button {
            self.button.push(button);
        }
        self.down = 0;
        for f in bytes[report::HEADER..].chunks(report::FINGER) {
            let sign = |v: u32| ((v << 19) as i32) >> 19;
            let x = sign(u32::from(f[0]) | u32::from(f[1] & 0x1f) << 8);
            let y = sign(u32::from(f[1]) >> 5 | u32::from(f[2]) << 3 | u32::from(f[3] & 3) << 11);
            let (state, id) = (f[3] >> 5, f[8] & 0xf);
            if state == 3 {
                self.paths.push(Path {
                    id,
                    from: (x, y),
                    most: 0,
                    began: ms,
                    ended: None,
                });
            }
            let path = self
                .paths
                .iter_mut()
                .rev()
                .find(|path| path.id == id && path.ended.is_none())
                .expect("a contact that started");
            path.most = path
                .most
                .max((x - path.from.0).abs())
                .max((y - path.from.1).abs());
            if state == 7 {
                path.ended = Some(ms);
            } else {
                self.down += 1;
            }
        }
        self.most_down = self.most_down.max(self.down);
    }

    /// The contacts that came and went within 300 ms, moving under 2 mm (95
    /// units): what a multitouch consumer takes for a finger's tap.
    fn taps(&self) -> usize {
        self.paths
            .iter()
            .filter(|path| path.most < 95 && path.ended.is_some_and(|at| at - path.began < 300))
            .count()
    }
}

struct Hand {
    pointer: Pointer,
    shared: &'static Shared,
    guest: Guest,
    time: u64,
    raw: bool,
}

impl Hand {
    fn new() -> Self {
        let shared = Box::leak(Box::new(Shared::new()));
        shared.enable();
        shared.set_screen(2560, 1600);
        Self {
            pointer: Pointer::default(),
            shared,
            guest: Guest::new(),
            time: 1_000_000,
            raw: false,
        }
    }

    fn run(&mut self, mut inputs: Vec<Input>) {
        if !self.raw {
            self.pointer
                .convert(self.shared, &mut inputs, self.time * 1000, HZ);
        }
        self.guest.take(&inputs);
    }

    fn pad(&mut self, buttons: u8, fingers: &[Finger]) {
        self.time += STEP;
        self.run(vec![Input::Touch(Frame::new(self.time, buttons, fingers))]);
    }

    /// `frames` frames of `ids` from `from`, each moving `by` um a frame.
    fn glide(&mut self, frames: i64, buttons: u8, fingers: &[Glide]) {
        for n in 0..frames {
            let now: Vec<Finger> = fingers
                .iter()
                .map(|&(id, (x, y), (dx, dy))| f(id, x + n * dx, y + n * dy))
                .collect();
            self.pad(buttons, &now);
        }
    }

    /// Nothing on the pad for `ms`: one empty frame, then silence with the
    /// input service still turning.
    fn off(&mut self, ms: u64) {
        self.pad(0, &[]);
        for _ in 0..ms / 5 {
            self.time += 5_000;
            self.run(Vec::new());
        }
    }
}

fn f(id: u8, x: i64, y: i64) -> Finger {
    Finger {
        id,
        x_um: x as u32,
        y_um: y as u32,
        tip: true,
        confident: true,
    }
}

/// A pad that sends one tip-up frame when a finger lifts, and no empty frame
/// after it (pull request 96), reuses the contact id for the next touch.
#[test]
fn a_lifted_tip_ends_the_touch_without_an_empty_frame() {
    let mut hand = Hand::new();
    hand.glide(40, 0, &[(1, (20_000, 30_000), (100, 0))]);
    let at = hand.shared.position();
    hand.pad(
        0,
        &[Finger {
            tip: false,
            ..f(1, 24_000, 30_000)
        }],
    );
    hand.time += 60_000;
    hand.glide(3, 0, &[(1, (90_000, 60_000), STILL)]);
    assert_eq!(hand.shared.position(), at);
}

#[test]
fn a_second_finger_joining_a_drag_drags_on() {
    let mut hand = Hand::new();
    hand.glide(3, 0, &[(1, (50_000, 40_000), STILL)]);
    hand.glide(30, 1, &[(1, (50_000, 40_000), STILL)]);
    let at = hand.shared.position().0;
    hand.glide(
        20,
        1,
        &[
            (1, (50_000, 40_000), STILL),
            (2, (70_000, 40_000), (300, 0)),
        ],
    );
    assert!(hand.shared.position().0 > at + 100);
    hand.off(100);
    assert_eq!(
        (&hand.guest.tablet[..], hand.guest.most_down),
        (&[1, 0][..], 0)
    );
}

#[test]
fn a_mouse_that_moved_during_a_tap_keeps_its_place() {
    let mut hand = Hand::new();
    hand.glide(5, 0, &[(1, (50_000, 40_000), STILL)]);
    hand.run(vec![Input::Motion { dx: 50, dy: 0 }]);
    let at = hand.shared.position();
    hand.off(60);
    assert_eq!((hand.shared.position(), hand.guest.taps()), (at, 1));
}

const STILL: (i64, i64) = (0, 0);

/// The model itself: fed the pad's frames as they are, a tap is a tap and a
/// flick is none.
#[test]
fn the_guest_model_tells_a_tap_from_a_flick() {
    let mut hand = Hand::new();
    hand.raw = true;
    hand.glide(10, 0, &[(1, (50_000, 40_000), (30, 0))]);
    hand.off(100);
    assert_eq!(hand.guest.taps(), 1);
    hand.glide(15, 0, &[(1, (50_000, 40_000), (900, 0))]);
    hand.off(100);
    assert_eq!((hand.guest.taps(), hand.guest.paths.len()), (1, 2));
}

#[test]
fn a_short_pointer_move_is_no_tap() {
    let mut hand = Hand::new();
    for _ in 0..3 {
        hand.glide(15, 0, &[(1, (50_000, 40_000), (900, 0))]);
        hand.off(100);
    }
    assert!(hand.shared.position().0 > 2000);
    assert_eq!(hand.guest.taps(), 0);
}

#[test]
fn a_tap_is_one_tap_where_the_pointer_was() {
    let mut hand = Hand::new();
    let at = hand.shared.position();
    hand.glide(10, 0, &[(1, (50_000, 40_000), (60, 40))]);
    hand.off(60);
    assert_eq!(hand.guest.taps(), 1);
    assert_eq!(hand.shared.position(), at);
    // And a double tap is two.
    hand.glide(8, 0, &[(1, (50_000, 40_000), STILL)]);
    hand.off(60);
    assert_eq!((hand.guest.taps(), hand.guest.down), (2, 0));
}

#[test]
fn a_quick_physical_click_is_one_click() {
    let mut hand = Hand::new();
    hand.glide(4, 0, &[(1, (50_000, 40_000), STILL)]);
    hand.glide(10, 1, &[(1, (50_000, 40_000), STILL)]);
    hand.glide(3, 0, &[(1, (50_000, 40_000), STILL)]);
    hand.off(500);
    assert_eq!(hand.guest.tablet, [1, 0]);
    assert_eq!((hand.guest.taps(), hand.guest.button.len()), (0, 0));
}

#[test]
fn a_thumb_press_under_a_pointing_finger_is_a_left_click_that_drags() {
    let mut hand = Hand::new();
    hand.glide(
        4,
        0,
        &[(1, (60_000, 30_000), STILL), (2, (50_000, 75_000), STILL)],
    );
    let at = hand.shared.position().0;
    hand.glide(
        12,
        1,
        &[
            (1, (60_000, 30_000), (300, 0)),
            (2, (50_000, 75_000), STILL),
        ],
    );
    assert!(hand.shared.position().0 > at + 50);
    hand.off(600);
    assert_eq!(hand.guest.tablet, [1, 0]);
    assert_eq!((hand.guest.taps(), hand.guest.button.len()), (0, 0));
    assert_eq!(hand.guest.down, 0);
}

#[test]
fn two_fingers_side_by_side_press_the_trackpad() {
    let mut hand = Hand::new();
    // Pointing, then a second finger beside it and a press: a right click.
    hand.glide(60, 0, &[(1, (30_000, 40_000), (300, 0))]);
    let both = [(1, (48_000, 40_000), STILL), (2, (66_000, 38_000), STILL)];
    hand.glide(5, 0, &both);
    hand.glide(10, 1, &both);
    assert_eq!((hand.guest.down, &hand.guest.button[..]), (2, &[true][..]));
    hand.off(100);
    assert_eq!(hand.guest.button, [true, false]);
    assert!(hand.guest.tablet.is_empty());
}

#[test]
fn a_thumb_resting_while_the_finger_points_makes_no_gesture() {
    let mut hand = Hand::new();
    // The thumb lands first and rests; the finger then points.
    hand.glide(60, 0, &[(2, (50_000, 75_000), STILL)]);
    let at = hand.shared.position().0;
    hand.glide(
        60,
        0,
        &[
            (2, (50_000, 75_000), (3, 0)),
            (1, (40_000, 30_000), (400, 0)),
        ],
    );
    assert!(hand.shared.position().0 > at + 500);
    assert_eq!(hand.guest.most_down, 0);
    // Two fingers then scroll beside the thumb: two reach the guest.
    let thumb = (2, (50_180, 75_000), STILL);
    hand.glide(3, 0, &[thumb]);
    hand.glide(
        30,
        0,
        &[
            thumb,
            (1, (40_000, 30_000), (0, 300)),
            (3, (58_000, 30_000), (0, 300)),
        ],
    );
    assert_eq!(hand.guest.most_down, 2);
    hand.off(600);
    assert_eq!((hand.guest.taps(), hand.guest.down), (0, 0));
}

#[test]
fn a_thumb_landing_while_the_finger_points_keeps_the_pointer_moving() {
    let mut hand = Hand::new();
    hand.glide(40, 0, &[(1, (20_000, 30_000), (400, 0))]);
    let at = hand.shared.position().0;
    hand.glide(
        40,
        0,
        &[
            (1, (36_000, 30_000), (400, 0)),
            (2, (50_000, 75_000), STILL),
        ],
    );
    assert!(hand.shared.position().0 > at + 400);
    hand.off(100);
    assert_eq!(hand.guest.most_down, 0);
    // Nor does one brushing the pad as the move ends.
    hand.glide(40, 0, &[(1, (20_000, 30_000), (400, 0))]);
    hand.glide(
        6,
        0,
        &[(1, (36_000, 30_000), STILL), (2, (50_000, 75_000), STILL)],
    );
    hand.off(100);
    assert_eq!(hand.guest.most_down, 0);
}

#[test]
fn a_move_that_turns_into_a_scroll_shows_both_fingers_where_they_are() {
    let mut hand = Hand::new();
    hand.glide(60, 0, &[(1, (10_000, 40_000), (500, 0))]);
    let at = hand.shared.position();
    hand.glide(
        40,
        0,
        &[
            (1, (39_500, 40_000), (0, 300)),
            (2, (57_500, 40_000), (0, 300)),
        ],
    );
    assert_eq!(hand.shared.position(), at, "a scroll moves no pointer");
    assert_eq!(hand.guest.down, 2);
    // 18 mm apart, at 7612 units over 160 mm.
    let apart = (hand.guest.paths[0].from.0 - hand.guest.paths[1].from.0).abs();
    assert!((850..=862).contains(&apart), "{apart}");
    assert!(hand.guest.paths.iter().all(|path| path.most > 400));
}

#[test]
fn a_two_finger_tap_reaches_the_guest_as_two_taps_and_moves_no_pointer() {
    let mut hand = Hand::new();
    let at = hand.shared.position();
    hand.glide(3, 0, &[(1, (50_000, 40_000), (60, 0))]);
    hand.glide(
        8,
        0,
        &[(1, (50_150, 40_000), STILL), (2, (68_000, 39_000), STILL)],
    );
    hand.glide(3, 0, &[(2, (68_000, 39_000), (100, 0))]);
    hand.off(100);
    assert_eq!((hand.guest.taps(), hand.guest.most_down), (2, 2));
    assert_eq!(hand.shared.position(), at);
}

#[test]
fn the_last_finger_of_a_scroll_does_not_throw_the_pointer() {
    let mut hand = Hand::new();
    let at = hand.shared.position();
    hand.glide(
        20,
        0,
        &[
            (1, (50_000, 20_000), (0, 900)),
            (2, (68_000, 20_000), (0, 900)),
        ],
    );
    hand.glide(4, 0, &[(2, (68_000, 38_000), (0, 900))]);
    hand.off(100);
    assert_eq!(hand.shared.position(), at);
    assert_eq!(hand.guest.down, 0);
}

#[test]
fn a_finger_after_a_scroll_stops_its_coasting_without_a_tap() {
    let mut hand = Hand::new();
    let scroll = [
        (1, (50_000, 20_000), (0, 900)),
        (2, (68_000, 20_000), (0, 900)),
    ];
    hand.glide(20, 0, &scroll);
    hand.off(200);
    // A short move: the guest sees a finger, long enough to be no tap.
    hand.glide(15, 0, &[(1, (50_000, 40_000), (900, 0))]);
    assert_eq!((hand.guest.down, hand.guest.paths.len()), (1, 3));
    hand.off(50);
    assert_eq!(hand.guest.down, 1);
    // A tap meanwhile waits for it, and is one tap alone.
    hand.glide(8, 0, &[(1, (50_000, 40_000), STILL)]);
    hand.off(500);
    assert_eq!((hand.guest.taps(), hand.guest.down), (1, 0));
    // A tap first after a scroll is a tap as it happens.
    hand.glide(20, 0, &scroll);
    hand.off(200);
    hand.glide(8, 0, &[(1, (50_000, 40_000), STILL)]);
    hand.off(0);
    assert_eq!((hand.guest.taps(), hand.guest.down), (2, 0));
}

#[test]
fn a_palm_never_reaches_the_guest_nor_taps() {
    let mut hand = Hand::new();
    let palm = Finger {
        confident: false,
        ..f(9, 10_000, 70_000)
    };
    for n in 0..20 {
        let y = 20_000 + 600 * n;
        hand.pad(0, &[palm, f(1, 50_000, y), f(2, 68_000, y)]);
    }
    assert_eq!(hand.guest.most_down, 2);
    hand.off(3_500);
    let taps = hand.guest.taps();
    // A contact the pad takes for a palm only as it lifts.
    hand.glide(8, 0, &[(1, (50_000, 70_000), STILL)]);
    hand.pad(
        0,
        &[Finger {
            tip: false,
            confident: false,
            ..f(1, 50_000, 70_000)
        }],
    );
    hand.off(100);
    assert_eq!(hand.guest.taps(), taps);
}

#[test]
fn a_lift_the_pad_lost_does_not_throw_the_pointer() {
    let mut hand = Hand::new();
    hand.glide(40, 0, &[(1, (20_000, 30_000), (100, 0))]);
    let at = hand.shared.position();
    hand.time += 150_000;
    hand.glide(3, 0, &[(1, (100_000, 60_000), STILL)]);
    assert_eq!(hand.shared.position(), at);
}

#[test]
fn bunched_frames_move_as_far_as_spread_ones_and_make_no_tap() {
    let mut spread = Hand::new();
    spread.glide(15, 0, &[(1, (20_000, 40_000), (400, 0))]);
    spread.off(100);
    let mut bunched = Hand::new();
    let mut inputs: Vec<Input> = (0..15)
        .map(|n| {
            let time = bunched.time + STEP * (n + 1);
            Input::Touch(Frame::new(
                time,
                0,
                &[f(1, 20_000 + 400 * n as i64, 40_000)],
            ))
        })
        .collect();
    bunched.time += STEP * 16;
    inputs.push(Input::Touch(Frame::lifted(bunched.time)));
    bunched.run(inputs);
    assert_eq!(bunched.shared.position(), spread.shared.position());
    assert_eq!((bunched.guest.taps(), bunched.guest.down), (0, 0));
}

#[test]
fn a_pad_silent_under_a_still_finger_makes_no_tap() {
    let mut hand = Hand::new();
    hand.glide(40, 0, &[(1, (20_000, 30_000), (100, 0))]);
    hand.time += 400_000;
    hand.glide(5, 0, &[(1, (23_950, 30_000), (20, 0))]);
    hand.off(500);
    assert_eq!((hand.guest.taps(), hand.guest.paths.len()), (0, 0));
}

/// Any sequence of landings, lifts, moves, palms, presses and silences ends
/// with nothing held once the pad is empty.
#[test]
fn nothing_stays_down_after_any_sequence() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 16) % below
    };
    for _ in 0..300 {
        let mut hand = Hand::new();
        let mut down: Vec<(Finger, i64)> = Vec::new();
        let mut buttons = 0;
        for _ in 0..200 {
            match random(24) {
                0..=2 if down.len() < 5 => {
                    let id = (0..6)
                        .find(|id| down.iter().all(|(finger, _)| finger.id != *id))
                        .unwrap();
                    let at = f(id, random(126_900) as i64, random(82_000) as i64);
                    down.push((at, random(5) as i64 * 300));
                }
                3..=4 if !down.is_empty() => {
                    down.remove(random(down.len() as u64) as usize);
                }
                5 => buttons ^= 1,
                6 if !down.is_empty() => down[0].0.confident = false,
                7 => hand.time += random(300_000),
                8 => hand.run(Vec::new()),
                _ => {}
            }
            for (finger, by) in &mut down {
                finger.x_um = (finger.x_um + *by as u32).min(126_900);
            }
            let fingers: Vec<Finger> = down.iter().map(|(finger, _)| *finger).collect();
            hand.pad(buttons, &fingers);
        }
        hand.off(1_000);
        assert_eq!(hand.guest.down, 0);
        assert_ne!(hand.guest.button.last(), Some(&true));
        assert!(matches!(hand.guest.tablet.last(), None | Some(0)));
    }
}
