//! A precision touchpad's frames with the host cursor and `--trackpad`: what
//! moves the host's pointer and what the guest's trackpad sees ([`Touch`]).
//!
//! One finger moves the host's pointer and the guest's trackpad does not see
//! it: shown to the guest as a finger that stays still, a pointer move
//! shorter than a tap was a tap, so it clicked. A touch that was one, short
//! and still by libinput's measures ([`TAP_US`], [`SLOP_UM`]), is given to
//! the guest as it lifts, with the pad's own times, so macOS's Tap to click
//! setting decides what it does; the pointer goes back to where the finger
//! landed. A press under one finger is the tablet's alone.
//!
//! Two or more fingers are a gesture, the guest's, each shown where it is.
//! A finger that joins one that already pointed, or lay still for
//! [`SETTLED_US`], decides by how the two move: both, a gesture; one, that
//! one points and the other rests (a thumb), unseen. Palms are never shown.
//! The last finger of a gesture moves no pointer for [`SETTLE_US`], as
//! fingers do not lift together.
//!
//! After a scroll the guest coasts until a finger touches, so the next
//! finger is shown, still. Should it be no tap, it stays shown for
//! [`NO_TAP_US`] even when it lifts sooner, which no guest takes for a tap;
//! the same holds for a shown finger whose press went with the tablet.
use super::{TOUCH_UM_PER_COUNT, curve};
use alloc::vec::Vec;
use stela_drivers::input::multitouch::{Finger, Frame};

/// libinput's tap timeout and tap motion threshold (evdev-mt-touchpad-tap.c
/// `DEFAULT_TAP_TIMEOUT_PERIOD` and `DEFAULT_TAP_MOVE_THRESHOLD`).
const TAP_US: u64 = 180_000;
const SLOP_UM: i64 = 1_300;
/// A lone finger down this long no longer starts a gesture by the mere
/// landing of a second.
const SETTLED_US: u64 = 300_000;
/// How long a gesture's last finger moves no pointer.
const SETTLE_US: u64 = 100_000;
/// How long a shown finger that is no tap stays shown at least.
const NO_TAP_US: u64 = 400_000;
/// How long after a scroll the guest may still coast.
const COAST_US: u64 = 3_000_000;
/// A touching pad reports every few milliseconds: past this gap (Linux
/// hid-multitouch's sticky-finger timeout) a contact found elsewhere is a
/// new one, whose lift and landing were lost; one still there stayed.
const LOST_US: u64 = 100_000;
/// Two fingers pressing together are at most this far apart, across and
/// down; further, the lower one is a thumb.
const TOGETHER_UM: (i64, i64) = (40_000, 20_000);
/// The frames of a tap given the guest, its lift aside.
const TAP_FRAMES: usize = 5;

/// Where a touchpad press goes, chosen as it starts and kept until every
/// button is released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    Tablet,
    Trackpad,
}

/// A contact as the guest's trackpad sees it: its identifier there, how far
/// the guest sees it from where it is, and the host's time it was first
/// shown.
#[derive(Clone, Copy, Debug)]
struct Shown {
    id: u8,
    short: (i64, i64),
    since: u64,
    /// The guest must not take it for a tap.
    no_tap: bool,
}

#[derive(Clone, Copy, Debug)]
struct Contact {
    id: u8,
    at: (i64, i64),
    /// Its travel in this frame.
    by: (i64, i64),
    landed: (i64, i64),
    /// Where it was when the fingers down last changed, or were last
    /// compared, and whether it went [`SLOP_UM`] from there since.
    from: (i64, i64),
    roamed: bool,
    palm: bool,
    resting: bool,
    shown: Option<Shown>,
}

impl Contact {
    fn points(&self) -> bool {
        !self.palm && !self.resting
    }

    fn rebase(&mut self) {
        self.from = self.at;
        self.roamed = false;
    }

    fn seen(&self) -> Option<Finger> {
        self.shown.map(|shown| Finger {
            id: shown.id,
            x_um: (self.at.0 - shown.short.0).clamp(0, i64::from(u32::MAX)) as u32,
            y_um: (self.at.1 - shown.short.1).clamp(0, i64::from(u32::MAX)) as u32,
            tip: true,
            confident: !self.palm,
        })
    }
}

/// A lone touch that may still be a tap.
#[derive(Debug)]
struct Tap {
    id: u8,
    began: u64,
    times: Vec<u64>,
}

/// What the touchpad did since the counts were last taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchCounts {
    pub frames: u64,
    /// Touches given the guest as one finger's tap, and those as short that
    /// moved too far for one.
    pub taps: u64,
    pub flicks: u64,
    /// Presses given the tablet, and the guest's trackpad.
    pub clicks: u64,
    pub pad_clicks: u64,
    /// Gestures, and those of them that took over from a pointing finger.
    pub gestures: u64,
    pub handovers: u64,
    /// Fingers found resting, and contacts found to be palms.
    pub rests: u64,
    pub palms: u64,
    /// Silences of the pad a contact came out of elsewhere, and the longest time between two
    /// frames of one touch by the pad's clock.
    pub lost: u64,
    pub longest_gap_us: u64,
    /// The most contacts at once.
    pub most: u64,
}

/// What one frame does.
#[derive(Debug, Default)]
pub(super) struct Taken {
    /// The pointer's travel, in 1/256 pixels.
    pub travel: Option<(i32, i32)>,
    /// A touch that may be a tap began: where the pointer is now is where
    /// [`Self::home`] puts it back.
    pub landed: bool,
    pub home: bool,
    /// The frame's press goes with the tablet.
    pub tablet: bool,
    /// What the guest's trackpad is given.
    pub frames: Vec<Frame>,
}

#[derive(Debug, Default)]
pub(super) struct Touch {
    contacts: Vec<Contact>,
    gesture: bool,
    /// The gesture moved.
    scrolled: bool,
    press: Option<Press>,
    tap: Option<Tap>,
    /// When the pad last scanned a frame, when the fingers down last
    /// changed, until when a gesture's last finger moves no pointer, and
    /// when a finger last moved it, by the pad's clock.
    last: u64,
    since: u64,
    settle: u64,
    moved: u64,
    /// The host's time the last scroll ended.
    coasting: Option<u64>,
    next_id: u8,
    /// Lifted fingers still shown, each until this host time.
    lingering: Vec<(Finger, u64)>,
    /// Taps waiting for them: the finger and its frames' times, lift last.
    waiting: Vec<(Finger, Vec<u64>)>,
    /// The last frame given the guest: its time, the host's then, and
    /// whether it held anything.
    sent: (u64, u64),
    holding: bool,
    counts: TouchCounts,
}

fn distance(a: (i64, i64), b: (i64, i64)) -> i64 {
    let (x, y) = (a.0 - b.0, a.1 - b.1);
    (x * x + y * y).isqrt()
}

/// Whether two contacts `a` and `b` far moved together: the lesser at least
/// a third as far.
fn both(a: i64, b: i64) -> bool {
    a.min(b) * 3 >= a.max(b)
}

impl Touch {
    pub fn counts(&mut self) -> TouchCounts {
        core::mem::take(&mut self.counts)
    }

    fn fresh_id(&mut self) -> u8 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    fn show(&mut self, index: usize, now: u64) {
        let id = self.fresh_id();
        self.contacts[index].shown = Some(Shown {
            id,
            short: (0, 0),
            since: now,
            no_tap: false,
        });
    }

    /// The contacts that point: neither palms nor resting.
    fn pointing(&self) -> Vec<usize> {
        (0..self.contacts.len())
            .filter(|&n| self.contacts[n].points())
            .collect()
    }

    fn rebase(&mut self) {
        self.contacts.iter_mut().for_each(Contact::rebase);
    }

    /// Give the guest a frame of `fingers` at `time`, never before the last.
    fn send(&mut self, time: u64, now: u64, buttons: u8, fingers: &[Finger], out: &mut Vec<Frame>) {
        let time = time.max(self.sent.0);
        self.sent = (time, now);
        self.holding = buttons != 0 || !fingers.is_empty();
        out.push(Frame::new(time, buttons, fingers));
    }

    fn seen(&self) -> Vec<Finger> {
        self.contacts
            .iter()
            .filter_map(Contact::seen)
            .chain(self.lingering.iter().map(|(finger, _)| *finger))
            .collect()
    }

    /// At host time `now`: lift the fingers shown long enough, and give the
    /// taps that waited for them.
    pub fn idle(&mut self, now: u64) -> Vec<Frame> {
        let mut out = Vec::new();
        let lingered = self.lingering.len();
        self.lingering.retain(|&(_, until)| now < until);
        if self.lingering.len() != lingered {
            let time = self.sent.0 + now.saturating_sub(self.sent.1);
            let buttons = u8::from(self.press == Some(Press::Trackpad));
            self.send(time, now, buttons, &self.seen(), &mut out);
        }
        self.give_taps(now, &mut out);
        out
    }

    fn give_taps(&mut self, now: u64, out: &mut Vec<Frame>) {
        if !self.lingering.is_empty() {
            return;
        }
        for (finger, times) in core::mem::take(&mut self.waiting) {
            let base = self.seen();
            let mut with = base.clone();
            with.push(finger);
            let later = match times.first() {
                Some(&first) if first <= self.sent.0 => self.sent.0 + 1_000 - first,
                _ => 0,
            };
            let (lift, touching) = times.split_last().expect("a tap's lift");
            let kept = touching.len().min(TAP_FRAMES);
            for n in 0..kept {
                let time = touching[n * (touching.len() - 1) / (kept - 1).max(1)];
                self.send(time + later, now, 0, &with, out);
                if let Some(frame) = out.last_mut() {
                    *frame = frame.keep();
                }
            }
            self.send(lift + later, now, 0, &base, out);
            if let Some(frame) = out.last_mut() {
                *frame = frame.keep();
            }
        }
    }

    /// Take `frame`, read at host time `now` in microseconds.
    pub fn take(&mut self, frame: &Frame, now: u64) -> Taken {
        let mut taken = Taken {
            frames: self.idle(now),
            ..Taken::default()
        };
        let time = frame.time_us;
        self.counts.frames += 1;
        let mut lost = false;
        if !self.contacts.is_empty() {
            let gap = time.saturating_sub(self.last);
            self.counts.longest_gap_us = self.counts.longest_gap_us.max(gap);
            if gap > LOST_US {
                let contacts = self.contacts.len();
                self.contacts.retain(|contact| {
                    frame.fingers().iter().all(|finger| {
                        let at = (i64::from(finger.x_um), i64::from(finger.y_um));
                        finger.id != contact.id || distance(at, contact.at) < SLOP_UM
                    })
                });
                lost = self.contacts.len() != contacts;
                if lost {
                    self.counts.lost += 1;
                    self.tap = None;
                }
            }
        }
        self.last = time;
        let before: Vec<u8> = self
            .contacts
            .iter()
            .filter(|contact| contact.points())
            .map(|contact| contact.id)
            .collect();
        let settled = time.saturating_sub(self.since) > SETTLED_US
            || self.contacts.iter().any(|c| c.points() && c.roamed);
        self.lift(frame, now, &mut taken);
        self.follow(frame);

        let mut fingers = self.pointing();
        let ids: Vec<u8> = fingers.iter().map(|&n| self.contacts[n].id).collect();
        if ids != before {
            let joined = before.len() == 1 && ids.len() == 2 && ids.contains(&before[0]);
            if fingers.len() < 2 {
                self.end_gesture(fingers.len(), time, now);
            } else if !self.gesture && self.press != Some(Press::Tablet) && !(joined && settled) {
                self.begin_gesture(&mut taken);
            }
            if let [only] = fingers[..]
                && before.is_empty()
                && frame.buttons == 0
                && !lost
            {
                self.tap = Some(Tap {
                    id: self.contacts[only].id,
                    began: time,
                    times: Vec::new(),
                });
                taken.landed = true;
                if self
                    .coasting
                    .take()
                    .is_some_and(|ended| now.saturating_sub(ended) < COAST_US)
                    && self.contacts[only].shown.is_none()
                {
                    self.show(only, now);
                }
            }
            self.rebase();
            self.since = time;
        }
        self.press(frame.buttons, &mut taken);
        fingers = self.pointing();
        let travel = self.steer(&fingers, time, &mut taken);
        self.watch_tap(&fingers, time);
        self.reveal(now);
        if let Some((dx, dy)) = travel.filter(|&by| by != (0, 0)) {
            let gain = i64::from(self.gain(dx, dy, time));
            let scale = |by: i64| {
                (by * gain / TOUCH_UM_PER_COUNT).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                    as i32
            };
            taken.travel = Some((scale(dx), scale(dy)));
        }
        taken.tablet = self.press == Some(Press::Tablet);
        let buttons = if taken.tablet { 0 } else { frame.buttons };
        let seen = self.seen();
        if self.holding || buttons != 0 || !seen.is_empty() {
            self.send(time, now, buttons, &seen, &mut taken.frames);
        }
        self.give_taps(now, &mut taken.frames);
        taken
    }

    /// Drop the contacts that left the pad or lifted their tip.
    fn lift(&mut self, frame: &Frame, now: u64, taken: &mut Taken) {
        let mut kept = Vec::with_capacity(self.contacts.len());
        for mut contact in core::mem::take(&mut self.contacts) {
            let listed = frame.fingers().iter().find(|f| f.id == contact.id);
            if listed.is_some_and(|finger| finger.tip) {
                kept.push(contact);
                continue;
            }
            // A pad may call a contact a palm only as it lifts.
            let palm = contact.palm || listed.is_some_and(|finger| !finger.confident);
            if let Some(tap) = self.tap.take_if(|tap| tap.id == contact.id) {
                let short = frame.time_us.saturating_sub(tap.began) <= TAP_US;
                if short && !palm && frame.buttons == 0 {
                    self.counts.taps += 1;
                    taken.home = true;
                    if contact.shown.is_none() {
                        contact.at = contact.landed;
                        let finger = Finger {
                            id: self.fresh_id(),
                            x_um: contact.at.0 as u32,
                            y_um: contact.at.1 as u32,
                            tip: true,
                            confident: true,
                        };
                        let mut times = tap.times;
                        times.push(frame.time_us);
                        self.waiting.push((finger, times));
                    }
                } else if let Some(shown) = &mut contact.shown {
                    shown.no_tap = true;
                }
            }
            if let (Some(shown), Some(finger)) = (contact.shown, contact.seen())
                && shown.no_tap
                && now < shown.since + NO_TAP_US
            {
                self.lingering.push((finger, shown.since + NO_TAP_US));
            }
        }
        self.contacts = kept;
    }

    /// Move the contacts to where `frame` has them, and add the new ones.
    fn follow(&mut self, frame: &Frame) {
        let touching = frame.fingers().iter().filter(|finger| finger.tip);
        for finger in touching.clone() {
            let at = (i64::from(finger.x_um), i64::from(finger.y_um));
            let contact = match self.contacts.iter_mut().position(|c| c.id == finger.id) {
                Some(n) => &mut self.contacts[n],
                None => {
                    self.contacts.push(Contact {
                        id: finger.id,
                        at,
                        by: (0, 0),
                        landed: at,
                        from: at,
                        roamed: false,
                        palm: false,
                        resting: false,
                        shown: None,
                    });
                    self.contacts.last_mut().expect("just added")
                }
            };
            contact.by = (at.0 - contact.at.0, at.1 - contact.at.1);
            contact.at = at;
            contact.roamed |= distance(at, contact.from) >= SLOP_UM;
            if !finger.confident && !core::mem::replace(&mut contact.palm, true) {
                self.counts.palms += 1;
            }
        }
        self.counts.most = self.counts.most.max(touching.count() as u64);
        // A resting finger that moves with no other down points again.
        if !self.contacts.iter().any(Contact::points)
            && let Some(contact) = self
                .contacts
                .iter_mut()
                .find(|c| c.resting && !c.palm && c.roamed)
        {
            contact.resting = false;
        }
    }

    fn begin_gesture(&mut self, taken: &mut Taken) {
        self.gesture = true;
        self.scrolled = false;
        self.counts.gestures += 1;
        self.lingering.clear();
        self.waiting.clear();
        // The first finger's travel before the second landed was no move.
        taken.home |= self.tap.take().is_some();
    }

    fn end_gesture(&mut self, left: usize, time: u64, now: u64) {
        if core::mem::replace(&mut self.gesture, false) {
            if left != 0 {
                self.settle = time + SETTLE_US;
            }
            if self.scrolled {
                self.coasting = Some(now);
            }
        }
    }

    /// Where a press goes as it starts: the trackpad's under two or more
    /// fingers side by side, else the tablet's.
    fn press(&mut self, buttons: u8, taken: &mut Taken) {
        if buttons == 0 {
            self.press = None;
            return;
        }
        if self.press.is_some() {
            return;
        }
        let fingers = self.pointing();
        let thumb = match fingers[..] {
            [a, b] => {
                let (p, q) = (self.contacts[a].at, self.contacts[b].at);
                let apart = ((p.0 - q.0).abs(), (p.1 - q.1).abs());
                (apart.0 > TOGETHER_UM.0 || apart.1 > TOGETHER_UM.1).then_some(if p.1 > q.1 {
                    a
                } else {
                    b
                })
            }
            _ => None,
        };
        if fingers.len() >= 2 && thumb.is_none() {
            if !self.gesture {
                self.begin_gesture(taken);
                self.counts.handovers += 1;
            }
            self.counts.pad_clicks += 1;
            self.press = Some(Press::Trackpad);
            return;
        }
        if let Some(thumb) = thumb {
            self.contacts[thumb].resting = true;
            self.counts.rests += 1;
            self.gesture = false;
            self.rebase();
        }
        self.tap = None;
        for shown in self.contacts.iter_mut().filter_map(|c| c.shown.as_mut()) {
            shown.no_tap = true;
        }
        self.counts.clicks += 1;
        self.press = Some(Press::Tablet);
    }

    /// The travel that moves the host's pointer, in micrometres.
    fn steer(&mut self, fingers: &[usize], time: u64, taken: &mut Taken) -> Option<(i64, i64)> {
        if self.gesture {
            self.scrolled |= fingers.iter().any(|&n| self.contacts[n].roamed);
            return None;
        }
        let moved = |c: &Contact| distance(c.at, c.from);
        if self.press == Some(Press::Tablet) {
            // One finger may hold the press and another drag.
            return self
                .contacts
                .iter()
                .filter(|contact| !contact.palm)
                .map(|contact| contact.by)
                .max_by_key(|&by| distance(by, (0, 0)));
        }
        match *fingers {
            [one] => {
                let resting = (0..self.contacts.len())
                    .find(|&n| self.contacts[n].resting && !self.contacts[n].palm);
                if let Some(rest) = resting {
                    let (a, b) = (moved(&self.contacts[one]), moved(&self.contacts[rest]));
                    if a.max(b) >= SLOP_UM {
                        if both(a, b) {
                            self.contacts[rest].resting = false;
                            self.begin_gesture(taken);
                            self.counts.handovers += 1;
                            return None;
                        }
                        self.contacts[one].from = self.contacts[one].at;
                        self.contacts[rest].rebase();
                    }
                }
                (time >= self.settle).then_some(self.contacts[one].by)
            }
            [a, b] => {
                let (far_a, far_b) = (moved(&self.contacts[a]), moved(&self.contacts[b]));
                if far_a.max(far_b) < SLOP_UM {
                    return None;
                }
                if both(far_a, far_b) {
                    self.begin_gesture(taken);
                    self.counts.handovers += 1;
                    return None;
                }
                let (points, rests) = if far_a > far_b { (a, b) } else { (b, a) };
                self.contacts[rests].resting = true;
                self.counts.rests += 1;
                let Contact { at, from, .. } = self.contacts[points];
                self.rebase();
                self.contacts[points].roamed = true;
                Some((at.0 - from.0, at.1 - from.1))
            }
            _ => None,
        }
    }

    /// Whether the lone touch may still be a tap.
    fn watch_tap(&mut self, fingers: &[usize], time: u64) {
        let Some(tap) = &mut self.tap else {
            return;
        };
        let contact = self.contacts.iter_mut().find(|c| c.id == tap.id);
        let old = time.saturating_sub(tap.began) > TAP_US;
        if let Some(contact) = contact {
            let far = distance(contact.at, contact.landed) >= SLOP_UM;
            if !far && !old && !contact.palm && fingers.len() == 1 {
                tap.times.push(time);
                return;
            }
            self.counts.flicks += u64::from(far && !old);
            if let Some(shown) = &mut contact.shown {
                shown.no_tap = true;
            }
        }
        self.tap = None;
    }

    /// Show the guest a gesture's fingers where they are; otherwise the
    /// fingers it sees stay where it saw them.
    fn reveal(&mut self, now: u64) {
        for n in 0..self.contacts.len() {
            let gesture = self.gesture && !self.contacts[n].resting;
            let contact = &mut self.contacts[n];
            match &mut contact.shown {
                Some(shown) if !gesture => {
                    shown.short = (shown.short.0 + contact.by.0, shown.short.1 + contact.by.1);
                }
                // Moved on unseen: another finger, for the guest, rather
                // than one that jumped.
                Some(shown) if distance(shown.short, (0, 0)) >= SLOP_UM => self.show(n, now),
                None if gesture && !contact.palm => self.show(n, now),
                _ => {}
            }
        }
    }

    /// The mouse curve's gain ([`super::Pointer::gain`]) for `dx`, `dy`
    /// micrometres of travel in a frame scanned at `time`.
    fn gain(&mut self, dx: i64, dy: i64, time: u64) -> i32 {
        let (a, b) = (dx.unsigned_abs(), dy.unsigned_abs());
        let um = a.max(b) + a.min(b) / 2;
        let elapsed = match self.moved {
            0 => 50_000,
            last => time.saturating_sub(last).clamp(1_000, 50_000),
        };
        self.moved = time.max(1);
        // Counts a millisecond, in 1/256.
        let speed =
            u128::from(um) * 256 * 1000 / (TOUCH_UM_PER_COUNT as u128 * u128::from(elapsed));
        curve(speed.min(1 << 20) as i32)
    }
}
