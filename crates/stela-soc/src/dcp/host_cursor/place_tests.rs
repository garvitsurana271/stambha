//! The pointer shown against the one the guest clicks with: a guest that
//! reads the tablet's reports over USB, stalls, and draws its 128 by 128
//! pointer surface as WindowServer does, whole on the screen near its edges
//! with the image further across it.
use super::*;
use crate::{
    scanout::{PixelFormat, Surface},
    usb::{BusPeer, Reply, Token, hid::Peripheral},
};
use alloc::{boxed::Box, vec, vec::Vec};
use stela_drivers::input::multitouch::{Finger, Frame};

const HZ: u64 = 1_000_000_000;
const SIDE: i32 = 128;
const MS: u64 = crate::counter::FREQUENCY_HZ / 1000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    Arrow,
    Beam,
}

impl Look {
    fn hotspot(self) -> (i32, i32) {
        match self {
            Self::Arrow => (10, 10),
            Self::Beam => (24, 22),
        }
    }

    /// The pixel `x`, `y` from the hotspot.
    fn pixel(self, x: i32, y: i32) -> u32 {
        let inside = match self {
            Self::Arrow => x >= 0 && (0..34).contains(&y) && x <= y * 2 / 3,
            Self::Beam => (-18..18).contains(&y) && (x.abs() < 2 || y.abs() > 15 && x.abs() < 9),
        };
        if inside {
            0xff00_0000 | (x * 7 + y * 131) as u32 & 0xff_ffff
        } else {
            0
        }
    }
}

struct Guest {
    shared: &'static Shared,
    tracker: Tracker,
    pointer: Pointer,
    usb: Peripheral,
    size: (u32, u32),
    /// The guest's own pointer, its buttons, and where each press and
    /// release landed.
    at: (i32, i32),
    buttons: u8,
    landed: Vec<(i32, i32)>,
    look: Look,
    /// How many steps after reading a position the guest draws it, and the
    /// positions it had, a step each.
    lag: usize,
    had: Vec<(i32, i32)>,
    /// Its newest placement, the tip in that surface and what it shows.
    layer: Option<Layer>,
    drawn: ((i32, i32), Look),
    shows: Option<(i32, i32)>,
    surface: u64,
    time: u64,
    /// The tip on the screen and the host's position, each vblank.
    tips: Vec<((i32, i32), (i32, i32))>,
}

impl Guest {
    fn new(size: (u32, u32)) -> Self {
        let shared: &'static Shared = Box::leak(Box::new(Shared::new()));
        shared.enable();
        shared.set_screen(size.0, size.1);
        let mut usb = Peripheral::new();
        for mut setup in [[0, 5, 1, 0, 0, 0, 0, 0], [0, 9, 1, 0, 0, 0, 0, 0]] {
            usb.packet(0, Token::Setup, &mut setup).unwrap();
            usb.packet(0, Token::In, &mut [0; 64]).unwrap();
        }
        Self {
            shared,
            tracker: Tracker::new(shared),
            pointer: Pointer::default(),
            usb,
            size,
            at: (0, 0),
            buttons: 0,
            landed: Vec::new(),
            look: Look::Arrow,
            lag: 0,
            had: Vec::new(),
            layer: None,
            drawn: ((0, 0), Look::Arrow),
            shows: None,
            surface: 0,
            time: 1_000,
            tips: Vec::new(),
        }
    }

    fn inputs(&mut self, mut inputs: Vec<Input>) {
        self.pointer
            .convert(self.shared, &mut inputs, self.time * 1_000_000, HZ);
        for input in inputs {
            if !matches!(input, Input::Touch(_)) {
                self.usb.input(input).unwrap();
            }
        }
    }

    fn by(&mut self, dx: i16, dy: i16) {
        self.inputs(vec![Input::Motion { dx, dy }]);
    }

    /// Straight to `to`, as a host tablet.
    fn go(&mut self, to: (i32, i32)) {
        self.inputs(vec![Input::Move {
            x: tablet(to.0, self.size.0),
            y: tablet(to.1, self.size.1),
        }]);
    }

    /// The guest reads every report waiting.
    fn read(&mut self) {
        let mut report = [0; 64];
        while let Reply::Ack(7) = self.usb.packet(0x82, Token::In, &mut report).unwrap() {
            let at = |n: usize| u16::from_le_bytes([report[n], report[n + 1]]);
            self.at = (pixel(at(1), self.size.0), pixel(at(3), self.size.1));
            if report[0] != self.buttons {
                self.buttons = report[0];
                self.landed.push(self.at);
            }
        }
    }

    /// The guest draws its pointer at `at`.
    fn draw(&mut self, at: (i32, i32)) {
        let hotspot = self.look.hotspot();
        let origin = (
            (at.0 - hotspot.0).clamp(0, self.size.0 as i32 - SIDE),
            (at.1 - hotspot.1).clamp(0, self.size.1 as i32 - SIDE),
        );
        let tip = (at.0 - origin.0, at.1 - origin.1);
        self.shows = Some(at);
        self.surface = (self.surface + 1) % 3;
        let rect = |x, y| Rect {
            x,
            y,
            width: SIDE as u32,
            height: SIDE as u32,
        };
        let layer = Layer {
            surface: Surface {
                width: SIDE as u32,
                height: SIDE as u32,
                stride: SIDE as u32 * 4,
                format: PixelFormat::Bgra8888,
                iova: 0x8000 + 0x10000 * self.surface,
            },
            source: rect(0, 0),
            destination: rect(origin.0 as u32, origin.1 as u32),
            premultiplied: true,
            id: 7,
        };
        let pixels = (0..SIDE * SIDE)
            .map(|n| self.look.pixel(n % SIDE - tip.0, n / SIDE - tip.1))
            .collect();
        let image = Image::new(SIDE as usize, pixels);
        self.tracker
            .observe_image(&layer, self.size, self.time * MS, image);
        self.layer = Some(layer);
        self.drawn = (tip, self.look);
    }

    /// A vblank: where the display shows the tip the guest drew.
    fn vblank(&mut self) {
        self.tracker.tick(self.time * MS);
        let Some(layer) = self.layer else {
            return;
        };
        let shown = self.tracker.place(&layer, self.size).unwrap_or(layer);
        self.tracker.drew(&layer, &shown, self.size);
        let (tip, _) = self.drawn;
        let tip = (
            shown.destination.x as i32 - shown.source.x as i32 + tip.0,
            shown.destination.y as i32 - shown.source.y as i32 + tip.1,
        );
        self.tips.push((tip, self.shared.position()));
    }

    /// `ms` of the guest reading and drawing every 8 ms, or stalled.
    fn run(&mut self, ms: u64, stalled: bool) {
        for _ in 0..ms / 8 {
            self.time += 8;
            self.inputs(Vec::new());
            if !stalled {
                self.read();
                self.had.push(self.at);
                let at = self.had[self.had.len().saturating_sub(self.lag + 1)];
                if self.shows != Some(at) || self.look != self.drawn.1 {
                    self.draw(at);
                }
            }
            self.vblank();
        }
    }

    /// A guest whose arrow is known, at rest at `at`.
    fn ready(size: (u32, u32), at: (i32, i32)) -> Self {
        let mut guest = Self::new(size);
        for to in [(400, 300), (430, 340), at] {
            guest.go(to);
            guest.run(1_200, false);
        }
        guest.tips.clear();
        guest.shared.take();
        guest
    }

    /// Every vblank showed the tip at the host's position.
    fn true_to_host(&self) {
        let wrong: Vec<_> = self
            .tips
            .iter()
            .enumerate()
            .filter(|(_, (tip, host))| !near(*tip, *host))
            .collect();
        assert!(
            wrong.is_empty(),
            "{} of {}: {:?}",
            wrong.len(),
            self.tips.len(),
            &wrong[..wrong.len().min(6)]
        );
    }
}

#[test]
fn a_press_lands_where_it_was_made_however_late_the_guest_reads_it() {
    for stall in [50, 200, 950] {
        for (screen, at) in [((2560, 1600), (1200, 800)), ((1920, 1080), (900, 500))] {
            let mut guest = Guest::ready(screen, at);
            let mut made = Vec::new();
            for button in [1, 0, 1, 0] {
                for _ in 0..4 {
                    guest.by(15, 9);
                    guest.run(8, true);
                }
                made.push(guest.shared.position());
                guest.inputs(vec![Input::MouseButtons(button)]);
                guest.by(40, 20);
            }
            guest.run(stall, true);
            guest.run(400, false);
            assert_eq!(guest.landed, made, "{stall} ms");
            guest.true_to_host();
        }
    }
}

#[test]
fn near_the_edges_whatever_the_lag_the_tip_is_where_a_click_lands() {
    for screen in [(2560u32, 1600u32), (1920, 1080), (3840, 2160)] {
        let (right, bottom) = (screen.0 as i32 - 1, screen.1 as i32 - 1);
        for stall in [0, 50, 300, 950] {
            let mut guest = Guest::ready(screen, (right / 2, bottom - 300));
            // Down into the Dock, along it, to the corner, up the right
            // edge and to the top left, stalling on the way.
            for (dx, dy, steps) in [
                (1, 12, 34),
                (9, 0, 40),
                (40, 3, 50),
                (0, -9, 60),
                (-60, -50, 80),
            ] {
                for step in 0..steps {
                    guest.by(dx, dy);
                    guest.run(8, stall != 0 && step > steps / 2);
                }
                guest.run(stall, true);
                guest.run(320, false);
                assert!(near(guest.at, guest.shared.position()));
            }
            guest.true_to_host();
            let counts = guest.shared.take();
            assert_eq!((counts.jumps, counts.misses, counts.guessed), (0, 0, 0));
        }
    }
}

/// A guest slow to draw what it read, quicker or slower once the pointer is
/// in the band along an edge, then at rest there.
#[test]
fn near_the_edges_a_changing_drawing_lag_moves_the_tip_nowhere() {
    for (before, after) in [(10, 1), (1, 10), (6, 3), (0, 25)] {
        for (dx, dy) in [(0, 10), (10, 0), (7, 8)] {
            let mut guest = Guest::ready((2560, 1600), (2360, 1400));
            guest.lag = before;
            for step in 0..22 {
                if step == 12 {
                    guest.lag = after;
                }
                guest.by(dx, dy);
                guest.run(8, false);
            }
            guest.run(400, false);
            assert_eq!(guest.at, guest.shared.position());
            guest.true_to_host();
        }
    }
}

#[test]
fn a_shape_seen_before_is_right_at_once() {
    let mut guest = Guest::ready((2560, 1600), (600, 600));
    for look in [Look::Beam, Look::Arrow, Look::Beam, Look::Arrow] {
        guest.look = look;
        guest.by(20, 0);
        guest.run(1_200, false);
    }
    guest.tips.clear();
    for step in 0..400 {
        guest.look = if step / 20 % 2 == 0 {
            Look::Beam
        } else {
            Look::Arrow
        };
        guest.by(3, 3);
        guest.run(8, step % 50 > 30);
    }
    guest.true_to_host();
}

#[test]
fn a_new_shape_is_off_by_the_hotspots_difference_at_most_and_then_right() {
    let mut guest = Guest::ready((2560, 1600), (600, 600));
    guest.look = Look::Beam;
    for step in 0..30 {
        guest.by(4, step % 5);
        guest.run(8, step % 9 > 4);
    }
    // Stalled with an old placement on screen.
    guest.run(800, true);
    guest.run(1_200, false);
    for (tip, host) in &guest.tips {
        assert!(distance(*tip, *host) <= 20, "{tip:?} {host:?}");
    }
    assert!(near(guest.tips.last().unwrap().0, guest.shared.position()));
}

#[test]
fn a_small_move_the_guest_made_itself_is_followed_and_clicked_at() {
    let mut guest = Guest::ready((2560, 1600), (600, 600));
    guest.at = (640, 630);
    guest.run(8, false);
    guest.run(1_200, false);
    assert_eq!(guest.shared.position(), (640, 630));
    assert_eq!(guest.tips.last().unwrap().0, (640, 630));
    guest.inputs(vec![Input::MouseButtons(1)]);
    guest.read();
    assert_eq!(guest.landed, [(640, 630)]);
}

/// One finger on the touchpad alone, pressing as it moves, then the mouse
/// in turn with it.
#[test]
fn a_touchpad_press_lands_where_the_pointer_was_shown() {
    for mouse in [false, true] {
        let mut guest = Guest::ready((2560, 1600), (1200, 800));
        let mut made = Vec::new();
        for turn in 0..6 {
            for step in 0..24u32 {
                let finger = Finger {
                    id: 1,
                    x_um: 40_000 + step * 500,
                    y_um: 40_000 + turn * step * 100,
                    tip: true,
                    confident: true,
                };
                let frame = Frame::new(
                    guest.time * 1000,
                    u8::from((18..20).contains(&step)),
                    &[finger],
                );
                guest.inputs(vec![Input::Touch(frame)]);
                if step == 18 || step == 20 {
                    made.push(guest.shared.position());
                }
                guest.run(8, turn % 2 == 0);
            }
            guest.inputs(vec![Input::Touch(Frame::lifted(guest.time * 1000))]);
            for _ in 0..if mouse { 10 } else { 0 } {
                guest.by(-30, 5);
                guest.run(8, turn % 2 == 0);
            }
        }
        guest.run(400, false);
        assert_eq!(guest.landed, made);
        guest.true_to_host();
    }
}

#[test]
fn moves_wait_until_the_guest_has_read_a_tap() {
    let mut guest = Guest::ready((2560, 1600), (1200, 800));
    guest.shared.tap_waiting(true);
    guest.run(8, false);
    guest.by(50, 0);
    guest.run(80, false);
    assert_eq!(guest.at, (1200, 800));
    guest.shared.tap_waiting(false);
    guest.run(80, false);
    assert_eq!(guest.at, guest.shared.position());
    // A press takes its place with it, and no wait outlasts half a second.
    guest.shared.tap_waiting(true);
    guest.run(8, false);
    guest.by(50, 0);
    guest.inputs(vec![Input::MouseButtons(1)]);
    guest.run(8, false);
    assert_eq!(guest.landed, [guest.shared.position()]);
    guest.by(50, 0);
    guest.run(600, false);
    assert_eq!(guest.at, guest.shared.position());
}
