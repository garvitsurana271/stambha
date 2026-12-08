//! The host's own pointer, shown at the display's rate (`--host-cursor on`).
//!
//! WindowServer draws the pointer as a layer of its own: its cursor client
//! submits swaps that set layer 1 alone, a surface the CPU drew (128 by 128
//! on a 2560 by 1600 panel), placed with its hotspot at the pointer
//! ([`super::iomfb`]). Each move is a whole guest round trip: the host's
//! report reaches the guest's USB peripheral, then IOHIDFamily,
//! WindowServer's event loop and its cursor client, then a swap. Under
//! translation that came to 3-20 moves a second, 35-950 ms on average from
//! a report to the screen and up to 28 s at worst, on a 165 Hz panel (boot
//! 35, `CURSOR` lines).
//!
//! With the host cursor on, the host owns where the pointer is. A mouse's
//! motion (or a touchpad's, read as a mouse) is accelerated on the host
//! ([`Pointer`]) into a position the guest is given as its absolute
//! pointer's (the tablet interface of [`crate::usb::hid`]), which macOS
//! takes as it is: once the guest has read the report, guest and host agree
//! on the position exactly, so a click lands where the host shows the
//! pointer. The display ([`Tracker`]) shows the image the guest last gave
//! at the host's position less its hotspot, at each vblank the position
//! changed, whatever the guest's own frame rate.
//!
//! The hotspot is not in the swap. It is learned from the guest's own
//! placements: the guest shows its pointer at `position - hotspot` for a
//! position it was given, so each placement's origin plus the hotspot is one
//! of the positions recently given ([`Shared`] keeps the last [`HISTORY`]).
//! Until a hotspot is learned the guest's own placement is shown, as without
//! the host cursor. From then on the pointer is shown at the host's position
//! only, never at the guest's: a placement the hotspot does not explain
//! (counted as a miss) changes nothing until another hotspot is certain:
//!
//! - the host's pointer still for [`STILL_TICKS`]: the guest has caught up,
//!   so the hotspot is the newest position less the origin when that lies
//!   inside the surface (a new shape); outside it, the guest moved its
//!   pointer itself (a warp) and the host takes the guest's position as its
//!   own;
//! - while it moves: the one hotspot, give or take the guest's rounding,
//!   that the last [`CONFIRM`] placements it did not explain, at origins of
//!   their own, all share (motion along a straight line leaves several,
//!   which later placements narrow).
//!
//! Near the screen's edges WindowServer keeps its pointer layer whole on the
//! screen: the layer stays against the edge and the image is drawn further
//! across its surface (a 128 by 128 surface on a 1920 by 1080 monitor stays
//! at y 952 while the pointer is lower, over the Dock). Such a placement's
//! origin is not the position less the hotspot, so it teaches nothing of
//! the hotspot. The position it was for is taken as the one, among those it
//! fits, that the guest's last lag points at, and the layer is shown moved
//! by as far as the host's position is from that one ([`Tracker::place`]).
//! Read as hotspots, such placements gave Pajerito79's 0.6.5 test 3 (5, 72)
//! to (5, 88) over the Dock, each lost at the next move, and the display
//! went back and forth between the host's pointer and the guest's lagging
//! own, 38 times in ten seconds (`locks=38 unlocks=38`).
//!
//! Where the tip is in a surface is read from the surface's own pixels once
//! the shape is known ([`image`]), at an edge too, so no placement's
//! position is guessed. The guess took another of the positions a band
//! along an edge holds whenever the guest's lag changed, and kept it at
//! rest, so the pointer stood away from where a click landed (Garvit's
//! test6-n: the windows with placements at an edge had a `divergence_px` of
//! 321 to 573 at most, those without 38 and 73).
//!
//! A press always follows the position it was made at, in the tablet's one
//! queue. After a tap, which is the trackpad's, moves wait until the guest
//! has read it ([`Shared::tap_waiting`]).
//!
//! With `--trackpad`, the touchpad's frames go to the guest's trackpad,
//! which moves its pointer by one finger's travel itself, with macOS's
//! acceleration the host cannot follow. So one finger moves the host's
//! pointer instead, along the mouse's curve, and the guest's trackpad gets
//! that finger's taps alone, at the host's position; two or more fingers
//! (scrolling, gestures, a right click) reach it as they move. A press under
//! one finger goes with the tablet, as a mouse's does, so a click or drag
//! lands at the host's position; one under two fingers side by side stays on
//! the trackpad until released ([`touch`]).
//!
//! Positions are in the scanout's pixels; the guest's tablet covers the
//! screen, so a position is given as the tablet value whose pixel it is
//! whichever of the two usual scalings (by the logical maximum, or by one
//! more) the guest applies ([`tablet`]).
use super::super::scanout::{Layer, Rect};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use stela_drivers::input::{Input, POINTER_MAX};

mod image;
pub use image::Image;
use image::Images;
mod touch;
use touch::Touch;
pub use touch::TouchCounts;

/// The positions given the guest that a placement is matched against: at a
/// mouse's 1000 reports a second, half a second of motion.
pub const HISTORY: usize = 512;
/// The newest positions a placement is matched against.
const MATCHED: usize = 256;
/// The host's pointer is still once no position was given for this long,
/// in counter ticks (200 ms).
pub const STILL_TICKS: u64 = crate::counter::FREQUENCY_HZ / 5;
/// The guest has settled once the host gave no position and the guest
/// placed its pointer nowhere new for this long (1 s: the longest stall
/// seen was 950 ms).
const SETTLED_TICKS: u64 = crate::counter::FREQUENCY_HZ;
/// A new shape's hotspot this near the last one's, each way, is taken after
/// [`STILL_TICKS`] already.
const ALIKE: i32 = 32;
/// The guest's newest placements whose tip is kept.
const TIPS: usize = 16;
/// The pointer moving this far on screen with no position given is a jump.
const JUMP: u64 = 50;
/// How long moves still wait after the guest read a tap's last frame, and
/// how long they wait at most, in microseconds.
const TAP_GRACE_US: u64 = 30_000;
const TAP_HOLD_US: u64 = 500_000;
/// The largest pointer surface taken for a pointer, each way.
const LARGEST: u32 = 256;
/// The placements away from the edges the hotspot did not explain, each at
/// an origin of its own, that one new hotspot has to explain before it is
/// taken while the pointer moves.
const CONFIRM: usize = 3;
/// The guest's newest placements at an edge kept with the position each was
/// for.
const ANCHORS: usize = 8;
/// How far, in pixels each way, a placement may stand from a position and
/// still be its: the guest scales the tablet to points and its points to
/// pixels, each of which may round.
const NEAR: i32 = 2;
/// Fractional bits of the host's position.
const FRACTION: u32 = 8;
/// The pointer buttons the tablet interface carries: left, right, middle.
const TABLET_BUTTONS: u8 = 0b111;
/// A touchpad finger's travel, in micrometres, taken as one mouse count:
/// 800 counts an inch, a usual mouse's resolution, so one finger's travel
/// follows the mouse's curve ([`Pointer::gain`]).
const TOUCH_UM_PER_COUNT: i64 = 32;

/// What the input service and the display share: whether the host cursor
/// is on, the screen, the host's position, the positions given and the
/// counts reported each beat. One lives for the boot ([`HOST_CURSOR`]).
pub struct Shared {
    on: AtomicBool,
    /// `width << 32 | height`, zero until the display is placed.
    screen: AtomicU64,
    /// The host's position, `x << 32 | y` in 1/256 pixels.
    position: AtomicU64,
    /// The positions given, `x << 32 | y` in pixels, by [`Self::given`]
    /// modulo [`HISTORY`].
    history: [AtomicU64; HISTORY],
    given: AtomicU64,
    counts: [AtomicU64; COUNTS],
    /// Whether a hotspot is known, and the hotspot (`x << 32 | y`), as the
    /// display last set them.
    locked: AtomicBool,
    hotspot: AtomicU64,
    /// The guest has not read a tap given its trackpad yet.
    tap: AtomicBool,
    /// The guest is to be given the host's position again.
    again: AtomicBool,
    /// Where the display last showed the pointer's tip.
    tip: AtomicU64,
}

/// The host cursor of this boot.
pub static HOST_CURSOR: Shared = Shared::new();

const GIVEN: usize = 0;
const DRAWN: usize = 1;
const GUEST_MOVES: usize = 2;
const DIVERGED_TOTAL: usize = 3;
const DIVERGED_MOST: usize = 4;
const DIVERGED_SAMPLES: usize = 5;
const LOCKS: usize = 6;
const MISSES: usize = 7;
const WARPS: usize = 8;
const SHAPES: usize = 9;
const ALONE: usize = 10;
const GIVEN_UNLOCKED: usize = 11;
const EDGES: usize = 12;
const CLICKS: usize = 13;
const CLICKED_OFF: usize = 14;
const JUMPS: usize = 15;
const GUESSED: usize = 16;
const COUNTS: usize = 17;

/// What the host cursor did since the counts were last taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Positions given the guest.
    pub given: u64,
    /// Of them, those given before a hotspot was known: the display showed
    /// the guest's own placement then, at the guest's pace.
    pub given_unlocked: u64,
    /// Presents that moved the pointer to where the host put it, a swap of
    /// the guest's among them or not.
    pub drawn: u64,
    /// Of them, those with no swap of the guest's: the host's pointer
    /// alone moved.
    pub alone: u64,
    /// Guest placements of its pointer at a new origin.
    pub guest_moves: u64,
    /// How far the position the guest's pointer showed stood from the
    /// host's newest at the placements the hotspot explained, in pixels: in
    /// total, at most, and the placements.
    pub diverged_total: u64,
    pub diverged_most: u64,
    pub diverged_samples: u64,
    /// Hotspots taken: the first, and each that replaced another.
    pub locks: u64,
    /// Placements away from the edges the hotspot did not explain; the
    /// pointer stayed at the host's position with it.
    pub misses: u64,
    /// Placements the guest held whole on the screen against an edge.
    pub edges: u64,
    /// Moves the guest made itself that the host took as its position.
    pub warps: u64,
    /// New hotspots found while the host's pointer was still.
    pub shapes: u64,
    /// Presses given the tablet, and how far the position of one stood from
    /// where the display last showed the pointer, at most.
    pub clicks: u64,
    pub clicked_off: u64,
    /// Times the pointer moved over 50 pixels on screen with no position
    /// given meanwhile.
    pub jumps: u64,
    /// Placements whose tip the pixels did not tell.
    pub guessed: u64,
    /// Whether a hotspot is known now, and the hotspot.
    pub locked: bool,
    pub hotspot: (i32, i32),
}

fn pack(x: i32, y: i32) -> u64 {
    u64::from(x as u32) << 32 | u64::from(y as u32)
}

fn unpack(word: u64) -> (i32, i32) {
    ((word >> 32) as u32 as i32, word as u32 as i32)
}

impl Default for Shared {
    fn default() -> Self {
        Self::new()
    }
}

impl Shared {
    pub const fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            screen: AtomicU64::new(0),
            position: AtomicU64::new(0),
            history: [const { AtomicU64::new(0) }; HISTORY],
            given: AtomicU64::new(0),
            counts: [const { AtomicU64::new(0) }; COUNTS],
            locked: AtomicBool::new(false),
            hotspot: AtomicU64::new(0),
            tap: AtomicBool::new(false),
            again: AtomicBool::new(false),
            tip: AtomicU64::new(u64::MAX),
        }
    }

    /// Whether the guest has yet to read a tap given its trackpad.
    pub fn tap_waiting(&self, waiting: bool) {
        self.tap.store(waiting, Ordering::Relaxed);
    }

    /// Turn the host cursor on: the input service gives the guest absolute
    /// positions from then on, once the display has set the screen.
    pub fn enable(&self) {
        self.on.store(true, Ordering::Release);
    }

    pub fn on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// The screen is `width` by `height` pixels; the host's pointer starts
    /// at its middle.
    pub fn set_screen(&self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let first = self
            .screen
            .swap(u64::from(width) << 32 | u64::from(height), Ordering::AcqRel);
        if first == 0 {
            self.store((width / 2) as i32, (height / 2) as i32);
        }
    }

    pub fn screen(&self) -> Option<(u32, u32)> {
        match self.screen.load(Ordering::Acquire) {
            0 => None,
            word => Some(((word >> 32) as u32, word as u32)),
        }
    }

    /// The host's position in whole pixels.
    pub fn position(&self) -> (i32, i32) {
        let (x, y) = unpack(self.position.load(Ordering::Acquire));
        (x >> FRACTION, y >> FRACTION)
    }

    fn store(&self, x: i32, y: i32) {
        self.position
            .store(pack(x << FRACTION, y << FRACTION), Ordering::Release);
    }

    /// The host's position is `(x, y)`, clamped to the screen, and is given
    /// the guest: the history records it.
    pub fn place(&self, x: i32, y: i32) -> (i32, i32) {
        let (x, y) = self.set(x, y);
        self.give(x, y);
        (x, y)
    }

    /// The host's position is `(x, y)`, clamped to the screen.
    fn set(&self, x: i32, y: i32) -> (i32, i32) {
        let (width, height) = self.screen().unwrap_or((1, 1));
        let x = x.clamp(0, width as i32 - 1);
        let y = y.clamp(0, height as i32 - 1);
        self.store(x, y);
        (x, y)
    }

    /// Move the host's position by `(dx, dy)` counts at `gain` (in 1/256
    /// pixels a count), clamped to the screen of `width` by `height`; the
    /// whole pixels it reaches.
    fn advance(&self, dx: i32, dy: i32, gain: i32, width: u32, height: u32) -> (i32, i32) {
        let (x, y) = unpack(self.position.load(Ordering::Acquire));
        let clamp = |at: i32, by: i32, size: u32| {
            let most = (size as i64 - 1) << FRACTION;
            (i64::from(at) + i64::from(by) * i64::from(gain)).clamp(0, most) as i32
        };
        let (x, y) = (clamp(x, dx, width), clamp(y, dy, height));
        self.position.store(pack(x, y), Ordering::Release);
        (x >> FRACTION, y >> FRACTION)
    }

    /// Record that the guest was given `(x, y)`.
    fn give(&self, x: i32, y: i32) {
        let given = self.given.load(Ordering::Relaxed);
        self.history[given as usize % HISTORY].store(pack(x, y), Ordering::Relaxed);
        self.given.store(given + 1, Ordering::Release);
        self.count(GIVEN, 1);
        if !self.locked.load(Ordering::Relaxed) {
            self.count(GIVEN_UNLOCKED, 1);
        }
    }

    /// The positions given since boot.
    pub fn given(&self) -> u64 {
        self.given.load(Ordering::Acquire)
    }

    /// The newest `most` positions given, newest first, each once in a row.
    fn recent(&self, most: usize) -> Vec<(i32, i32)> {
        let given = self.given();
        let mut positions: Vec<(i32, i32)> = Vec::new();
        for back in 0..given.min(HISTORY as u64).min(most as u64) {
            let at = (given - 1 - back) as usize % HISTORY;
            let position = unpack(self.history[at].load(Ordering::Relaxed));
            if positions.last() != Some(&position) {
                positions.push(position);
            }
        }
        positions
    }

    /// The hotspots taken since the counts were last taken.
    fn locks(&self) -> u64 {
        self.counts[LOCKS].load(Ordering::Relaxed)
    }

    fn count(&self, which: usize, by: u64) {
        self.counts[which].fetch_add(by, Ordering::Relaxed);
    }

    fn most(&self, which: usize, value: u64) {
        self.counts[which].fetch_max(value, Ordering::Relaxed);
    }

    /// A present moved the pointer to where the host put it: `alone` with
    /// no swap of the guest's.
    pub fn drawn(&self, alone: bool) {
        self.count(DRAWN, 1);
        self.count(ALONE, u64::from(alone));
    }

    /// The counts since they were last taken, which start again from zero.
    pub fn take(&self) -> Counts {
        let take = |which: usize| self.counts[which].swap(0, Ordering::Relaxed);
        Counts {
            given: take(GIVEN),
            given_unlocked: take(GIVEN_UNLOCKED),
            drawn: take(DRAWN),
            alone: take(ALONE),
            guest_moves: take(GUEST_MOVES),
            diverged_total: take(DIVERGED_TOTAL),
            diverged_most: take(DIVERGED_MOST),
            diverged_samples: take(DIVERGED_SAMPLES),
            locks: take(LOCKS),
            misses: take(MISSES),
            edges: take(EDGES),
            warps: take(WARPS),
            shapes: take(SHAPES),
            clicks: take(CLICKS),
            clicked_off: take(CLICKED_OFF),
            jumps: take(JUMPS),
            guessed: take(GUESSED),
            locked: self.locked.load(Ordering::Relaxed),
            hotspot: unpack(self.hotspot.load(Ordering::Relaxed)),
        }
    }
}

/// The tablet value of pixel `at` of `size`: the middle of the pixel, so
/// that the guest's scaling by [`POINTER_MAX`] and by one more both land
/// in it.
pub fn tablet(at: i32, size: u32) -> u16 {
    let size = u64::from(size.max(1));
    let at = u64::from(at.max(0) as u32).min(size - 1);
    ((2 * at + 1) * u64::from(POINTER_MAX) / (2 * size)).min(u64::from(POINTER_MAX)) as u16
}

/// The pixel of `size` a tablet value `value` stands for.
pub fn pixel(value: u16, size: u32) -> i32 {
    (u64::from(value.min(POINTER_MAX)) * u64::from(size) / (u64::from(POINTER_MAX) + 1)) as i32
}

/// The input service's side: a mouse's motion made a position the guest's
/// tablet is given ([`Self::convert`]).
#[derive(Debug, Default)]
pub struct Pointer {
    /// The TSC at the last motion, zero before it.
    last_motion: u64,
    /// The buttons last given the tablet, and the mouse buttons past the
    /// tablet's three (side and extra) last given the mouse.
    tablet_buttons: Option<u8>,
    side_buttons: u8,
    /// The tablet buttons the mouse holds, and those a touchpad press
    /// given the tablet holds; the tablet is given both.
    mouse_tablet: u8,
    touch_tablet: u8,
    touch: Touch,
    /// The host's position, as [`Shared`] keeps it, when a touch that may
    /// be a tap landed, until a mouse moves.
    home: Option<u64>,
    /// The position the guest was last given, and, in microseconds, since
    /// when moves wait for a tap and when the guest had read it.
    sent: Option<(i32, i32)>,
    held_since: Option<u64>,
    tap_read: Option<u64>,
}

/// The gain, in 1/256 pixels a count, at `speed` counts a millisecond in
/// 1/256: one pixel a count up to one count a millisecond, then half a
/// pixel more for each count a millisecond faster, up to four.
fn curve(speed: i32) -> i32 {
    ((1 << FRACTION) + (speed - 256).max(0) / 2).min(4 << FRACTION)
}

impl Pointer {
    /// With the host cursor on and its screen set, turn `inputs`, read at
    /// TSC `now` (`tsc_hz` a second), into the guest's absolute pointer's:
    /// motion moves the host's position, given as one absolute move per run
    /// of motion; a host tablet's move sets it; a mouse's first three
    /// buttons go with the tablet, so a click is seen at the tablet's
    /// position, and its side buttons stay on the mouse. A touch frame's
    /// one finger moves it too, and [`Touch::take`] says what the guest's
    /// trackpad gets, some of it later, so this is called at every turn.
    pub fn convert(&mut self, shared: &Shared, inputs: &mut Vec<Input>, now: u64, tsc_hz: u64) {
        if !shared.on() {
            return;
        }
        let Some((width, height)) = shared.screen() else {
            return;
        };
        let now_us = (u128::from(now) * 1_000_000 / u128::from(tsc_hz.max(1))) as u64;
        let late = self.touch.idle(now_us).into_iter().map(Input::Touch);
        let hold = self.hold(shared, now_us);
        let again = !hold && shared.again.swap(false, Ordering::AcqRel);
        if !inputs.iter().any(|input| {
            matches!(
                input,
                Input::Motion { .. }
                    | Input::Move { .. }
                    | Input::MouseButtons(_)
                    | Input::Touch(_)
            )
        }) {
            inputs.splice(0..0, late);
            // A move that waited for a tap, or one the guest lost.
            if again || !hold && self.sent.is_some_and(|sent| sent != shared.position()) {
                self.give(shared, inputs);
            }
            return;
        }
        let gain = self.gain(inputs, now, tsc_hz);
        let mut converted = Vec::with_capacity(inputs.len());
        converted.extend(late);
        // Each run of motion is given as one move.
        let mut moved = false;
        for input in inputs.drain(..) {
            if !matches!(input, Input::Motion { .. } | Input::Touch(_))
                && core::mem::take(&mut moved)
                && !hold
            {
                self.give(shared, &mut converted);
            }
            match input {
                Input::Motion { dx, dy } => {
                    self.home = None;
                    shared.advance(dx.into(), dy.into(), gain, width, height);
                    moved = true;
                }
                Input::Move { x, y } => {
                    self.home = None;
                    shared.set(pixel(x, width), pixel(y, height));
                    self.give(shared, &mut converted);
                }
                Input::MouseButtons(held) => {
                    self.mouse_tablet = held & TABLET_BUTTONS;
                    self.give_buttons(shared, &mut converted);
                    let side = held & !TABLET_BUTTONS;
                    if side != self.side_buttons {
                        self.side_buttons = side;
                        converted.push(Input::MouseButtons(side));
                    }
                }
                Input::Touch(frame) => {
                    let taken = self.touch.take(&frame, now_us);
                    if taken.home
                        && let Some(home) = self.home.take()
                        && shared.position.swap(home, Ordering::AcqRel) != home
                    {
                        moved = true;
                    }
                    if taken.landed {
                        self.home = Some(shared.position.load(Ordering::Acquire));
                    }
                    if let Some((dx, dy)) = taken.travel {
                        shared.advance(dx, dy, 1, width, height);
                        moved = true;
                    }
                    // The position first, so a press or a tap lands there.
                    let tapped = taken.home && self.sent != Some(shared.position());
                    if core::mem::take(&mut moved) && !hold || tapped {
                        self.give(shared, &mut converted);
                    }
                    self.touch_tablet = if taken.tablet {
                        frame.buttons & TABLET_BUTTONS
                    } else {
                        0
                    };
                    self.give_buttons(shared, &mut converted);
                    converted.extend(taken.frames.into_iter().map(Input::Touch));
                }
                other => converted.push(other),
            }
        }
        if moved && !hold {
            self.give(shared, &mut converted);
        }
        *inputs = converted;
    }

    /// Whether moves wait for the guest to read a tap.
    fn hold(&mut self, shared: &Shared, now_us: u64) -> bool {
        if shared.tap.load(Ordering::Relaxed) {
            let since = *self.held_since.get_or_insert(now_us);
            self.tap_read = None;
            return now_us.saturating_sub(since) < TAP_HOLD_US;
        }
        if self.held_since.is_none() {
            return false;
        }
        let read = *self.tap_read.get_or_insert(now_us);
        if now_us.saturating_sub(read) < TAP_GRACE_US {
            return true;
        }
        (self.held_since, self.tap_read) = (None, None);
        false
    }

    /// Give the guest the host's position.
    fn give(&mut self, shared: &Shared, converted: &mut Vec<Input>) {
        let Some((width, height)) = shared.screen() else {
            return;
        };
        let (x, y) = shared.position();
        self.sent = Some((x, y));
        shared.give(x, y);
        converted.push(Input::Move {
            x: tablet(x, width),
            y: tablet(y, height),
        });
    }

    /// What the touchpad did since this was last called.
    pub fn touch_counts(&mut self) -> TouchCounts {
        self.touch.counts()
    }

    /// Give the tablet the buttons the mouse and a touchpad press hold,
    /// when they changed.
    fn give_buttons(&mut self, shared: &Shared, converted: &mut Vec<Input>) {
        let held = self.mouse_tablet | self.touch_tablet;
        // None held is what the tablet starts with: nothing to give.
        let before = self.tablet_buttons.replace(held).unwrap_or(0);
        if before == held {
            return;
        }
        // A button's report has the position the tablet last had: not the
        // host's before the first move, while one waits, or after a move
        // of the guest's own that the host followed.
        let position = shared.position();
        if self.sent != Some(position) {
            self.give(shared, converted);
        }
        converted.push(Input::Buttons(held));
        if held & !before != 0 {
            shared.count(CLICKS, 1);
            let tip = shared.tip.load(Ordering::Relaxed);
            if tip != u64::MAX {
                shared.most(CLICKED_OFF, distance(position, unpack(tip)));
            }
        }
    }

    /// The gain of the motion in `inputs`, in 1/256 pixels a count, from
    /// its speed since the last motion: one pixel a count up to one count a
    /// millisecond, then half a pixel more for each count a millisecond
    /// faster, up to four (a host curve near macOS's default mouse
    /// tracking at 1x; the guest's own acceleration does not apply to an
    /// absolute pointer). The time since the last motion counts as 1 to 50
    /// ms, so the first motion after a rest is slow and precise.
    fn gain(&mut self, inputs: &[Input], now: u64, tsc_hz: u64) -> i32 {
        let counts: u64 = inputs
            .iter()
            .map(|input| match *input {
                Input::Motion { dx, dy } => {
                    let (a, b) = (dx.unsigned_abs(), dy.unsigned_abs());
                    u64::from(a.max(b)) + u64::from(a.min(b)) / 2
                }
                _ => 0,
            })
            .sum();
        if counts == 0 {
            return 1 << FRACTION;
        }
        let tsc_hz = tsc_hz.max(1000);
        let elapsed = match self.last_motion {
            0 => tsc_hz / 20,
            last => now.saturating_sub(last).clamp(tsc_hz / 1000, tsc_hz / 20),
        };
        self.last_motion = now.max(1);
        // Counts a millisecond, in 1/256.
        let speed = u128::from(counts) * 256 * u128::from(tsc_hz) / (1000 * u128::from(elapsed));
        curve(speed.min(1 << 20) as i32)
    }
}

/// Where a pointer layer's whole surface stands, and its size: its
/// destination less its source's offset, as a guest that clips a pointer at
/// the screen's edges by its source would leave it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    origin: (i32, i32),
    size: (i32, i32),
}

impl Shape {
    /// `layer` as a pointer on a `screen`: shown unscaled, from a surface
    /// no larger than [`LARGEST`] each way, whose source leaves out only
    /// what lies past the screen's edges. `None` for any other layer.
    fn of(layer: &Layer, screen: (u32, u32)) -> Option<Self> {
        let (source, destination, surface) = (layer.source, layer.destination, layer.surface);
        if (source.width, source.height) != (destination.width, destination.height)
            || surface.width > LARGEST
            || surface.height > LARGEST
        {
            return None;
        }
        let whole = |start: u32, length: u32, at: u32, size: u32, screen: u32| {
            (start == 0 || at == 0) && (start + length == size || at + length >= screen)
        };
        if !whole(
            source.x,
            source.width,
            destination.x,
            surface.width,
            screen.0,
        ) || !whole(
            source.y,
            source.height,
            destination.y,
            surface.height,
            screen.1,
        ) {
            return None;
        }
        Some(Self {
            origin: (
                destination.x as i32 - source.x as i32,
                destination.y as i32 - source.y as i32,
            ),
            size: (surface.width as i32, surface.height as i32),
        })
    }

    fn holds(&self, hotspot: (i32, i32)) -> bool {
        (0..self.size.0).contains(&hotspot.0) && (0..self.size.1).contains(&hotspot.1)
    }

    /// Whether the whole surface stands against the screen's left or right
    /// edge, and against its top or bottom: where WindowServer holds its
    /// pointer layer whole on the screen and draws the image further across
    /// the surface instead, so the origin there is not the position less
    /// the hotspot.
    fn edges(&self, screen: (u32, u32)) -> (bool, bool) {
        let edge = |at: i32, size: i32, screen: u32| at == 0 || at + size == screen as i32;
        (
            edge(self.origin.0, self.size.0, screen.0),
            edge(self.origin.1, self.size.1, screen.1),
        )
    }

    /// Whether this placement is the guest's pointer at position `at` with
    /// `hotspot`: on each axis its origin is the position less the hotspot,
    /// or, against an edge, that held whole on the screen.
    fn shows(&self, at: (i32, i32), hotspot: (i32, i32), screen: (u32, u32)) -> bool {
        let axis = |origin: i32, at: i32, hotspot: i32, size: i32, screen: u32| {
            let free = at - hotspot;
            let last = (screen as i32 - size).max(0);
            (origin - free).abs() <= NEAR
                || ((origin == 0 || origin == last) && (origin - free.clamp(0, last)).abs() <= NEAR)
        };
        axis(self.origin.0, at.0, hotspot.0, self.size.0, screen.0)
            && axis(self.origin.1, at.1, hotspot.1, self.size.1, screen.1)
    }
}

fn near(a: (i32, i32), b: (i32, i32)) -> bool {
    (a.0 - b.0).abs() <= NEAR && (a.1 - b.1).abs() <= NEAR
}

fn distance(a: (i32, i32), b: (i32, i32)) -> u64 {
    let (dx, dy) = (i64::from(a.0 - b.0), i64::from(a.1 - b.1));
    (dx * dx + dy * dy).unsigned_abs().isqrt()
}

/// A placement away from the edges that the hotspot shown did not explain:
/// its origin, its surface's size and every hotspot a position given could
/// have placed it with.
#[derive(Debug)]
struct Evidence {
    origin: (i32, i32),
    size: (i32, i32),
    candidates: Vec<(i32, i32)>,
}

/// A placement's surface (its I/O address), its origin and the tip in it.
type Tip = (u64, (i32, i32), (i32, i32));

/// The display's side: the hotspot learned from the guest's placements
/// ([`Self::observe`]) and the pointer layer shown at the host's position
/// ([`Self::place`]).
pub struct Tracker {
    shared: &'static Shared,
    /// The hotspot, once learned: the pointer is shown at the host's
    /// position from then on, with this one until a new one is certain.
    hotspot: Option<(i32, i32)>,
    /// The newest placements the hotspot did not explain since it last
    /// explained one, oldest first, [`CONFIRM`] at most.
    evidence: Vec<Evidence>,
    /// How many positions back the one the guest last showed away from the
    /// edges was: a placement at an edge is taken to lag as far.
    lag: usize,
    /// The guest's newest placements at an edge, each origin with the
    /// position it was for, oldest first, [`ANCHORS`] at most.
    anchors: Vec<((i32, i32), (i32, i32))>,
    /// The guest's last placement's origin.
    origin: Option<(i32, i32)>,
    /// The positions given at the last look, and the counter when that
    /// count last changed.
    given: u64,
    still_since: u64,
    /// The shapes the guest drew; the tip of each of its newest placements
    /// whose pixels told it, by surface and origin; and the newest
    /// placement, if away from the edges, until the guest settled at it.
    images: Images,
    tips: Vec<Tip>,
    last: Option<(Shape, u64)>,
    /// Where the tip was last shown, and the positions given by then.
    drawn: Option<((i32, i32), u64)>,
}

impl Tracker {
    pub fn new(shared: &'static Shared) -> Self {
        Self {
            shared,
            hotspot: None,
            evidence: Vec::new(),
            lag: 0,
            anchors: Vec::new(),
            origin: None,
            given: shared.given(),
            still_since: 0,
            images: Images::default(),
            tips: Vec::new(),
            last: None,
            drawn: None,
        }
    }

    pub fn shared(&self) -> &'static Shared {
        self.shared
    }

    /// Whether the pointer is shown at the host's position: once a hotspot
    /// is learned, for the rest of the boot.
    pub fn locked(&self) -> bool {
        self.hotspot.is_some()
    }

    /// The display looked at counter `now`.
    pub fn tick(&mut self, now: u64) {
        let given = self.shared.given();
        if given != self.given {
            self.given = given;
            self.still_since = now;
        }
        self.settle(now);
    }

    fn still(&self, now: u64) -> bool {
        self.shared.given() == self.given && now.saturating_sub(self.still_since) >= STILL_TICKS
    }

    /// Show the pointer with `hotspot` from now on.
    fn lock(&mut self, hotspot: (i32, i32)) {
        self.evidence.clear();
        if self.hotspot.replace(hotspot) != Some(hotspot) {
            self.shared.count(LOCKS, 1);
        }
        self.shared.locked.store(true, Ordering::Relaxed);
        self.shared
            .hotspot
            .store(pack(hotspot.0, hotspot.1), Ordering::Relaxed);
    }

    /// The guest showed the position `shown` while the host's newest was
    /// `newest`.
    fn diverged(&self, newest: (i32, i32), shown: (i32, i32)) {
        let diverged = distance(newest, shown);
        self.shared.count(DIVERGED_TOTAL, diverged);
        self.shared.most(DIVERGED_MOST, diverged);
        self.shared.count(DIVERGED_SAMPLES, 1);
    }

    /// The guest placed its pointer as `layer` on a `screen`, in a swap it
    /// submitted at counter `now`.
    pub fn observe(&mut self, layer: &Layer, screen: (u32, u32), now: u64) {
        self.tick(now);
        let still = self.still(now);
        self.guess(layer, screen, now, still);
    }

    /// [`Self::observe`] without the surface's pixels, the guest taken to
    /// have caught up if `still`.
    fn guess(&mut self, layer: &Layer, screen: (u32, u32), now: u64, still: bool) {
        // A layer that is no pointer (a video in its slot) shows as the
        // guest placed it ([`Self::place`]) and tells nothing of the hotspot.
        let Some(shape) = Shape::of(layer, screen) else {
            return;
        };
        let origin = shape.origin;
        if self.origin.replace(origin) != Some(origin) {
            self.shared.count(GUEST_MOVES, 1);
        }
        let positions = self.shared.recent(MATCHED);
        let Some(&newest) = positions.first() else {
            return;
        };
        let (left_right, top_bottom) = shape.edges(screen);
        if left_right || top_bottom {
            self.shared.count(EDGES, 1);
            self.anchor(&shape, &positions, screen, still);
            return;
        }
        if let Some(hotspot) = self.hotspot {
            // The position shown: the one the hotspot puts nearest, the
            // newest of equals.
            let shown = positions
                .iter()
                .enumerate()
                .map(|(back, &(x, y))| (back, (x, y), (x - origin.0, y - origin.1)))
                .filter(|&(.., candidate)| near(candidate, hotspot))
                .min_by_key(|&(back, _, candidate)| (distance(candidate, hotspot), back));
            if let Some((back, shown, _)) = shown {
                self.lag = back;
                self.evidence.clear();
                self.diverged(newest, shown);
                return;
            }
            // Kept: the pointer stays where the host's is, with this
            // hotspot, until another is certain.
            self.shared.count(MISSES, 1);
        }
        if still {
            let hotspot = (newest.0 - origin.0, newest.1 - origin.1);
            if shape.holds(hotspot) {
                // A new shape at rest: the guest has caught up.
                if self.hotspot.is_some() {
                    self.shared.count(SHAPES, 1);
                }
                self.lock(hotspot);
            } else if let Some(hotspot) = self.hotspot {
                // The guest moved its pointer itself: the host follows.
                let placed = self
                    .shared
                    .place(origin.0 + hotspot.0, origin.1 + hotspot.1);
                self.given = self.shared.given();
                self.still_since = now;
                self.shared.count(WARPS, 1);
                self.lock((placed.0 - origin.0, placed.1 - origin.1));
            }
            return;
        }
        self.challenge(&shape, &positions);
    }

    /// [`Self::observe`] with the surface's pixels, `None` when they could
    /// not be read or hold nothing.
    pub fn observe_image(
        &mut self,
        layer: &Layer,
        screen: (u32, u32),
        now: u64,
        image: Option<Image>,
    ) {
        let (Some(image), Some(shape)) = (image, Shape::of(layer, screen)) else {
            self.last = None;
            self.observe(layer, screen, now);
            return;
        };
        self.tick(now);
        let origin = shape.origin;
        let key = layer.surface.iova;
        self.tips
            .retain(|&(at, from, _)| (at, from) != (key, origin));
        let edges = shape.edges(screen);
        let edge = edges.0 || edges.1;
        let tip = if edge {
            self.last = None;
            self.images.tip(&image, edges)
        } else {
            self.last = Some((shape, now));
            self.images.whole(image).hotspot
        };
        let Some(tip) = tip else {
            self.shared.count(GUESSED, 1);
            // A shape not seen before may be learned as it moves; at rest
            // [`Self::settle`] learns it.
            let before = self.shared.locks();
            self.guess(layer, screen, now, false);
            if !edge
                && self.shared.locks() != before
                && let (Some(hotspot), Some(known)) = (self.hotspot, self.images.newest())
            {
                known.hotspot = Some(hotspot);
                known.agreed = Some(origin);
            }
            return;
        };
        if !edge && self.hotspot != Some(tip) {
            self.lock(tip);
        }
        if self.origin.replace(origin) != Some(origin) {
            self.shared.count(GUEST_MOVES, 1);
        }
        self.shared.count(EDGES, u64::from(edge));
        if self.tips.len() == TIPS {
            self.tips.remove(0);
        }
        self.tips.push((key, origin, tip));
        let guest = (origin.0 + tip.0, origin.1 + tip.1);
        let positions = self.shared.recent(MATCHED);
        match positions.iter().position(|&at| near(at, guest)) {
            Some(back) => {
                self.lag = back;
                self.diverged(positions[0], positions[back]);
            }
            None => self.shared.count(MISSES, 1),
        }
    }

    /// Once the guest has settled at its last placement, away from the
    /// edges, its pointer is taken to be at the position last given: a
    /// shape's hotspot is learned from it until it is sure. A sure one says
    /// where the guest's pointer is. Elsewhere than the host's, it is at a
    /// position given before, and is given the newest again, or the guest
    /// moved it itself, and the host follows.
    fn settle(&mut self, now: u64) {
        let Some((shape, at)) = self.last else {
            return;
        };
        let rested = now.saturating_sub(self.still_since.max(at));
        if rested < STILL_TICKS {
            return;
        }
        let positions = self.shared.recent(MATCHED);
        let (Some(&newest), Some(known)) = (positions.first(), self.images.newest()) else {
            return;
        };
        let origin = shape.origin;
        let held = (newest.0 - origin.0, newest.1 - origin.1);
        let alike = self
            .hotspot
            .is_none_or(|(x, y)| (held.0 - x).abs() <= ALIKE && (held.1 - y).abs() <= ALIKE);
        if rested < SETTLED_TICKS && (known.hotspot.is_some() || !alike) {
            return;
        }
        if rested >= SETTLED_TICKS {
            self.last = None;
        }
        if known.hotspot.is_some_and(|hotspot| near(hotspot, held)) {
            known.sure |= known.agreed.replace(origin).is_some_and(|at| at != origin);
        } else if let (Some(hotspot), true) = (known.hotspot, known.sure) {
            let guest = (origin.0 + hotspot.0, origin.1 + hotspot.1);
            if positions.iter().any(|&at| near(at, guest)) {
                self.shared.again.store(true, Ordering::Release);
            } else {
                self.shared.place(guest.0, guest.1);
                self.given = self.shared.given();
                self.still_since = now;
                self.shared.count(WARPS, 1);
            }
        } else if shape.holds(held) {
            known.hotspot = Some(held);
            known.agreed = Some(origin);
            self.tips.retain(|&(_, from, _)| from != origin);
            self.shared.count(SHAPES, 1);
            self.lock(held);
        }
    }

    /// The tip in `layer`'s surface, if its pixels told it.
    fn tip(&self, layer: &Layer, shape: &Shape) -> Option<(i32, i32)> {
        self.tips
            .iter()
            .rev()
            .find(|&&(key, origin, _)| (key, origin) == (layer.surface.iova, shape.origin))
            .map(|&(.., tip)| tip)
    }

    /// The display showed the guest's pointer `layer` as `shown`.
    pub fn drew(&mut self, layer: &Layer, shown: &Layer, screen: (u32, u32)) {
        let (Some(hotspot), Some(shape)) = (self.hotspot, Shape::of(layer, screen)) else {
            return;
        };
        let tip = self.tip(layer, &shape).unwrap_or(hotspot);
        let at = (
            shown.destination.x as i32 - shown.source.x as i32 + tip.0,
            shown.destination.y as i32 - shown.source.y as i32 + tip.1,
        );
        self.shared.tip.store(pack(at.0, at.1), Ordering::Relaxed);
        let given = self.shared.given();
        if let Some((before, then)) = self.drawn.replace((at, given))
            && then == given
            && distance(before, at) > JUMP
        {
            self.shared.count(JUMPS, 1);
        }
    }

    /// A placement at an edge: the position it was for, among those it
    /// fits with the hotspot the one whose lag is nearest the guest's last,
    /// is kept for showing it ([`Self::place`]).
    fn anchor(&mut self, shape: &Shape, positions: &[(i32, i32)], screen: (u32, u32), still: bool) {
        // At rest the guest has caught up.
        let lag = if still { 0 } else { self.lag }.min(positions.len() - 1);
        let fitting = self.hotspot.and_then(|hotspot| {
            positions
                .iter()
                .enumerate()
                .filter(|&(_, &at)| shape.shows(at, hotspot, screen))
                .min_by_key(|&(back, _)| back.abs_diff(lag))
                .map(|(_, &at)| at)
        });
        if let Some(shown) = fitting {
            self.diverged(positions[0], shown);
        }
        let shown = fitting.unwrap_or(positions[lag]);
        self.anchors.retain(|&(at, _)| at != shape.origin);
        if self.anchors.len() == ANCHORS {
            self.anchors.remove(0);
        }
        self.anchors.push((shape.origin, shown));
    }

    /// A moving placement away from the edges that the hotspot did not
    /// explain: a hotspot that the last [`CONFIRM`] such placements, at
    /// origins of their own, all share (exactly, or within a pixel or two
    /// for the guest's rounding) is taken once it is the only one.
    fn challenge(&mut self, shape: &Shape, positions: &[(i32, i32)]) {
        let origin = shape.origin;
        let mut candidates: Vec<(i32, i32)> = Vec::new();
        for &(x, y) in positions {
            let candidate = (x - origin.0, y - origin.1);
            if shape.holds(candidate) && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        if self
            .evidence
            .last()
            .is_some_and(|last| last.size != shape.size)
        {
            self.evidence.clear();
        }
        if self
            .evidence
            .last()
            .is_some_and(|last| last.origin == origin)
        {
            self.evidence.pop();
        }
        if self.evidence.len() == CONFIRM {
            self.evidence.remove(0);
        }
        self.evidence.push(Evidence {
            origin,
            size: shape.size,
            candidates,
        });
        if self.evidence.len() < CONFIRM {
            return;
        }
        let (newest, older) = self.evidence.split_last().expect("one was pushed");
        let kept = |close: fn((i32, i32), (i32, i32)) -> bool| -> Vec<(i32, i32)> {
            newest
                .candidates
                .iter()
                .copied()
                .filter(|&candidate| {
                    older.iter().all(|placement| {
                        placement
                            .candidates
                            .iter()
                            .any(|&other| close(other, candidate))
                    })
                })
                .collect()
        };
        let one = |found: &[(i32, i32)]| match found {
            [first, rest @ ..] if rest.iter().all(|&other| near(other, *first)) => Some(*first),
            _ => None,
        };
        let exact = kept(|a, b| a == b);
        let found = if exact.is_empty() {
            // The guest's rounding may move a placement a pixel or two.
            one(&kept(near))
        } else {
            one(&exact)
        };
        if let Some(hotspot) = found {
            self.lock(hotspot);
        }
    }

    /// `layer`, the guest's pointer on a `screen`, shown at the host's
    /// position instead once the hotspot is known; `None` before, or for a
    /// layer that is no pointer. Only the part on the screen is shown.
    pub fn place(&self, layer: &Layer, screen: (u32, u32)) -> Option<Layer> {
        let hotspot = self.hotspot?;
        let shape = Shape::of(layer, screen)?;
        let (x, y) = self.shared.position();
        let told = self.tip(layer, &shape);
        let hotspot = told.unwrap_or(hotspot);
        let mut origin = (x - hotspot.0, y - hotspot.1);
        // Against an edge the guest drew its image further across the
        // surface for the position it showed: the layer moves by as far as
        // the host's position is from that one.
        let (left_right, top_bottom) = shape.edges(screen);
        if (left_right || top_bottom)
            && told.is_none()
            && let Some(&(_, shown)) = self
                .anchors
                .iter()
                .rev()
                .find(|&&(at, _)| at == shape.origin)
        {
            if left_right {
                origin.0 = shape.origin.0 + x - shown.0;
            }
            if top_bottom {
                origin.1 = shape.origin.1 + y - shown.1;
            }
        }
        let skipped = (
            origin.0.min(0).saturating_neg(),
            origin.1.min(0).saturating_neg(),
        );
        let at = (origin.0.max(0), origin.1.max(0));
        let width = (shape.size.0 - skipped.0).min(screen.0 as i32 - at.0);
        let height = (shape.size.1 - skipped.1).min(screen.1 as i32 - at.1);
        if width <= 0 || height <= 0 {
            return None;
        }
        let (width, height) = (width as u32, height as u32);
        Some(Layer {
            source: Rect {
                x: skipped.0 as u32,
                y: skipped.1 as u32,
                width,
                height,
            },
            destination: Rect {
                x: at.0 as u32,
                y: at.1 as u32,
                width,
                height,
            },
            ..*layer
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod touch_tests;

#[cfg(test)]
mod place_tests;
