//! When `stela-boot`'s input service looks at the lock-key LEDs the guest
//! set on its keyboard (`engine::input`), and the line that says what they
//! became.
//!
//! macOS answers a Caps Lock press by sending the keyboard its LED output
//! report, a SET_REPORT the guest sends after it has taken the key, so the
//! LEDs are not yet set when the press is delivered. The service delivers
//! input under the devices' lock and reads the LEDs there; with no input to
//! deliver it takes that lock only to read them, every [`LOOK_MILLIS`] for
//! [`WATCH_MILLIS`] after the last delivery. Otherwise the new LEDs waited
//! for the next key or pointer motion to reach the host keyboard.

use alloc::{format, string::String};

/// How long after an input is delivered the guest's LEDs are looked at.
pub const WATCH_MILLIS: u64 = 2000;
/// How often they are looked at in that time.
pub const LOOK_MILLIS: u64 = 20;

/// When the guest's keyboard LEDs are next looked at without an input.
#[derive(Clone, Copy, Debug, Default)]
pub struct Watch {
    /// The counter until which they are watched, after the last delivery.
    until: Option<u64>,
    /// The counter at the last look.
    looked: u64,
}

impl Watch {
    /// An input was delivered at counter `now`, which counts `hz` a second;
    /// the delivery looked at the LEDs itself.
    pub fn delivered(&mut self, now: u64, hz: u64) {
        self.until = Some(now.wrapping_add(hz / 1000 * WATCH_MILLIS));
        self.looked = now;
    }

    /// Whether a turn with no input at counter `now` should look at the
    /// LEDs; a look it answers true to is counted as made.
    pub fn due(&mut self, now: u64, hz: u64) -> bool {
        let Some(until) = self.until else {
            return false;
        };
        // The counter wraps only after centuries; a signed difference keeps
        // the comparison right across it.
        if (now.wrapping_sub(until) as i64) > 0 {
            self.until = None;
            return false;
        }
        if now.wrapping_sub(self.looked) < hz / 1000 * LOOK_MILLIS {
            return false;
        }
        self.looked = now;
        true
    }
}

/// The `INPUT keyboard LEDs` line for `leds`, input LED codes as bits:
/// Num Lock bit 0, Caps Lock bit 1, Scroll Lock bit 2.
pub fn line(leds: u8) -> String {
    let on = |bit: u8| if leds & 1 << bit != 0 { "on" } else { "off" };
    format!(
        "INPUT keyboard LEDs caps={} num={} scroll={} (the guest's, sent to the host keyboards)\n",
        on(1),
        on(0),
        on(2)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: u64 = 24_000_000;
    const MS: u64 = HZ / 1000;

    #[test]
    fn nothing_is_looked_at_before_an_input() {
        let mut watch = Watch::default();
        assert!(!watch.due(100 * MS, HZ));
    }

    #[test]
    fn a_delivery_is_followed_by_a_look_each_period_until_the_watch_ends() {
        let mut watch = Watch::default();
        watch.delivered(1000 * MS, HZ);
        assert!(!watch.due(1000 * MS + 5 * MS, HZ), "the delivery looked");
        assert!(watch.due(1000 * MS + LOOK_MILLIS * MS, HZ));
        assert!(!watch.due(1000 * MS + LOOK_MILLIS * MS + 1, HZ));
        assert!(watch.due(1000 * MS + 2 * LOOK_MILLIS * MS, HZ));
        assert!(watch.due(1000 * MS + WATCH_MILLIS * MS, HZ));
        assert!(!watch.due(1000 * MS + WATCH_MILLIS * MS + LOOK_MILLIS * MS, HZ));
        // The watch ended; it stays ended until the next delivery.
        assert!(!watch.due(1000 * MS + 3 * WATCH_MILLIS * MS, HZ));
        watch.delivered(5000 * MS, HZ);
        assert!(watch.due(5000 * MS + LOOK_MILLIS * MS, HZ));
    }

    #[test]
    fn the_line_names_each_lock_key() {
        assert_eq!(
            line(0b010),
            "INPUT keyboard LEDs caps=on num=off scroll=off (the guest's, sent to the host \
             keyboards)\n"
        );
        assert!(line(0b101).starts_with("INPUT keyboard LEDs caps=off num=on scroll=on"));
    }
}
